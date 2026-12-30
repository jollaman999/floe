//! macOS: a promised file, written where the drop target asked for it while
//! it comes, with its progress on the file in Finder.
//!
//! [`fill`] writes the file as `<name>.floe-part` in the folder the drop
//! target named, and publishes an `NSProgress` for it as a file being
//! downloaded: Finder shows a progress bar on its icon and a cancel button.
//! Once every byte came and the sender's SHA-256 matched, the progress goes
//! and the file is renamed to `<name>` (`<name> 2` and so on when that is
//! taken, as Finder does), changed last when it was at its source and to
//! be run if it may there. A failed or cancelled file is removed.
//!
//! The parts that need no macOS calls are outside `imp`, so their tests run
//! on every platform.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use clip::files::meta::{self, FileMeta};

/// The suffix of a file still being written.
const PART_SUFFIX: &str = ".floe-part";
/// The longest file name macOS takes, in UTF-16 units.
const NAME_LONG: usize = 255;
/// How many names (`<name>`, `<name> 2`, ...) are tried before giving up.
const MAX_TRIES: u32 = 10_000;
/// How much is read and written at a time.
const CHUNK: usize = 256 * 1024;
/// The least progress worth telling Finder about, in bytes.
const MIN_STEP: u64 = 256 * 1024;
/// The error of a file cancelled in Finder.
pub(crate) const CANCELLED: &str = "cancelled in Finder";

/// Refuses a name that is not one plain file name: it comes from the other
/// machine and must not reach outside the folder.
pub(crate) fn checked_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err(format!("not a file name: {name:?}"));
    }
    Ok(())
}

/// `text` cut at its end to at most `max` UTF-16 units.
fn cut(text: &str, max: usize) -> &str {
    let mut units = 0;
    let end = text.char_indices().find(|(_, c)| {
        units += c.len_utf16();
        units > max
    });
    end.map_or(text, |(at, _)| &text[..at])
}

/// `name` with ` n` before its extension, as Finder names a second file of
/// the same name: `a.txt` -> `a 2.txt`. `n` 1 is `name` itself. What goes
/// before the number is cut when it would be longer than a name can be.
fn numbered(name: &str, n: u32) -> String {
    if n <= 1 {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    let end = format!(" {n}{ext}");
    match NAME_LONG.checked_sub(end.encode_utf16().count()) {
        Some(room) if room > 0 => format!("{}{end}", cut(stem, room)),
        // All extension.
        _ => {
            let n = format!(" {n}");
            format!("{}{n}", cut(name, NAME_LONG - n.len()))
        }
    }
}

/// The path of the part file of try `n` (see [`numbered`]). A name that
/// leaves no room for the suffix is cut, its number kept.
fn part_path(dir: &Path, name: &str, n: u32) -> PathBuf {
    let whole = format!("{}{PART_SUFFIX}", numbered(name, n));
    if whole.encode_utf16().count() <= NAME_LONG {
        return dir.join(whole);
    }
    let end = match n {
        0 | 1 => PART_SUFFIX.to_string(),
        _ => format!(" {n}{PART_SUFFIX}"),
    };
    dir.join(format!("{}{end}", cut(name, NAME_LONG - end.len())))
}

/// The first of `name`, `name 2`, ... in `dir` that `taken` says is free.
fn free_name(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    (1..=MAX_TRIES)
        .map(|n| dir.join(numbered(name, n)))
        .find(|p| !taken(p))
}

/// Whether something (a broken link too) is at `path`. Unknown counts as
/// taken, so nothing is replaced.
fn taken(path: &Path) -> bool {
    !matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

/// A byte count as `NSProgress` units (`int64_t`).
fn units(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

/// How many more bytes are written before Finder is told again: about a
/// thousandth of the file, at least [`MIN_STEP`].
fn report_step(size: u64) -> u64 {
    (size / 1000).max(MIN_STEP)
}

/// Where the progress of the file goes.
trait Progress {
    /// `done` bytes of the file are written.
    fn advance(&self, done: u64);
    /// Whether the user cancelled the file.
    fn cancelled(&self) -> bool;
}

/// Makes the part file of `name` in `dir`: `<name>.floe-part`, or
/// `<name> 2.floe-part` and so on when that is there (another file of the
/// same name on its way).
fn create_part(dir: &Path, name: &str) -> Result<(PathBuf, File), String> {
    for n in 1..=MAX_TRIES {
        let path = part_path(dir, name, n);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create {}: {e}", path.display())),
        }
    }
    Err(format!("no free name for {name} in {}", dir.display()))
}

/// Writes what `source` gives to `file` (at `path`) until it ends, which
/// must be after exactly `size` bytes, and tells `progress` as it goes.
fn copy(
    file: &mut File,
    path: &Path,
    size: u64,
    source: &mut impl Read,
    progress: &impl Progress,
) -> Result<(), String> {
    let mut buf = vec![0u8; CHUNK];
    let step = report_step(size);
    let (mut done, mut told) = (0u64, 0u64);
    loop {
        if progress.cancelled() {
            return Err(CANCELLED.into());
        }
        let n = match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("receiving: {e}")),
        };
        done += n as u64;
        if done > size {
            return Err(format!("more than the {size} bytes announced came"));
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("writing {}: {e}", path.display()))?;
        if done - told >= step || done == size {
            progress.advance(done);
            told = done;
        }
    }
    if done < size {
        return Err(format!("{done} of {size} bytes came"));
    }
    Ok(())
}

/// Writes the `size` bytes `source` gives as a part file in `dir`, its
/// progress shown by what `show` makes of the part file's path. Once all
/// came and `verdict` says the file is whole, the progress goes and the part
/// file gets what `meta` says and takes a free name, which is returned. On
/// failure the part file goes.
fn fill_with<P: Progress>(
    dir: &Path,
    name: &str,
    (size, meta): (u64, &FileMeta),
    mut source: impl Read,
    verdict: impl FnOnce() -> Result<(), String>,
    show: impl FnOnce(&Path) -> Result<P, String>,
) -> Result<PathBuf, String> {
    checked_name(name)?;
    let (part, mut file) = create_part(dir, name)?;
    let r = show(&part).and_then(|progress| {
        let r = copy(&mut file, &part, size, &mut source, &progress)
            .map_err(|e| {
                if progress.cancelled() {
                    CANCELLED.into()
                } else {
                    e
                }
            })
            .and_then(|()| verdict())
            .and_then(|()| {
                if progress.cancelled() {
                    Err(CANCELLED.into())
                } else {
                    Ok(())
                }
            });
        drop(progress);
        r
    });
    let r = r.and_then(|()| {
        // A volume that does not take them has the file all the same.
        let _ = meta::give_exec(&file, meta);
        let _ = meta::give_time(&file, meta);
        drop(file);
        let to = free_name(dir, name, taken)
            .ok_or_else(|| format!("no free name for {name} in {}", dir.display()))?;
        fs::rename(&part, &to)
            .map_err(|e| format!("renaming {} to {}: {e}", part.display(), to.display()))?;
        Ok(to)
    });
    if r.is_err() {
        let _ = fs::remove_file(&part);
    }
    r
}

/// Writes the file `name` of `size` bytes in `dir` from `source`, with its
/// progress on it in Finder, and returns where it is once whole. It is given
/// what `meta` says of it.
///
/// `source` gives the bytes as they come and ends (`Ok(0)`) after the last
/// one. `verdict` is called then, and only then: `Ok` when the sender's
/// SHA-256 matched what came. `on_cancel` is called, on any thread, when the
/// user cancels the file in Finder, so the caller can stop the transfer and
/// make `source` end with an error. It is called at most once, and may come
/// just after `fill` returned, with nothing left to stop.
///
/// Blocks until the file is done; not for the main thread.
#[cfg(target_os = "macos")]
pub(crate) fn fill(
    dir: &Path,
    name: &str,
    (size, meta): (u64, &FileMeta),
    source: impl Read,
    verdict: impl FnOnce() -> Result<(), String>,
    on_cancel: impl Fn() + Send + Sync + 'static,
) -> Result<PathBuf, String> {
    fill_with(dir, name, (size, meta), source, verdict, |part| {
        imp::FileProgress::publish(part, size, Box::new(on_cancel))
    })
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CStr, c_char, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::{Progress, units};

    type Id = *mut c_void;
    type Sel = *mut c_void;
    type Class = *mut c_void;

    /// Opaque structures only used by address.
    #[repr(C)]
    struct Opaque {
        _private: [u8; 0],
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Class;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        static NSProgressKindFile: Id;
        static NSProgressFileOperationKindKey: Id;
        static NSProgressFileOperationKindDownloading: Id;
        static NSProgressFileURLKey: Id;
    }

    // libclosure, in libSystem.
    unsafe extern "C" {
        static _NSConcreteStackBlock: Opaque;
    }

    /// `objc_msgSend` with the signature of the method called. The runtime
    /// entry point has none of its own and must be called through the right
    /// one.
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

    /// # Safety
    /// Calls into the Objective-C runtime.
    unsafe fn class(name: &CStr) -> Id {
        unsafe { objc_getClass(name.as_ptr()) }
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

    /// An `NSString` of a path, autoreleased.
    ///
    /// # Safety
    /// Calls into Foundation; keep a pool alive around it.
    unsafe fn path_string(path: &Path) -> Id {
        let bytes = path.as_os_str().as_bytes();
        unsafe {
            let fm = msg!(Id; class(c"NSFileManager"), c"defaultManager");
            msg!(Id; fm, c"stringWithFileSystemRepresentation:length:",
                bytes.as_ptr() as *const c_char => *const c_char, bytes.len() => usize)
        }
    }

    /// What the cancel button of the file calls.
    struct Hook {
        on_cancel: Box<dyn Fn() + Send + Sync>,
        /// Set by the first call: the caller hears of the cancel once.
        fired: AtomicBool,
    }

    /// A block literal (the clang Blocks ABI) of a `void (^)(void)` that
    /// calls a [`Hook`]. Made on the stack; whoever keeps it copies it, and
    /// each copy holds a reference to the hook of its own.
    #[repr(C)]
    struct Block {
        isa: *const Opaque,
        flags: i32,
        reserved: i32,
        invoke: unsafe extern "C" fn(*const Block),
        descriptor: *const Descriptor,
        hook: *const Hook,
    }

    /// The descriptor of [`Block`], with copy and dispose helpers and a
    /// signature.
    #[repr(C)]
    struct Descriptor {
        reserved: usize,
        size: usize,
        copy: unsafe extern "C" fn(*mut Block, *const Block),
        dispose: unsafe extern "C" fn(*const Block),
        signature: *const c_char,
    }

    // SAFETY: never changed; the signature is a static string.
    unsafe impl Sync for Descriptor {}

    const BLOCK_HAS_COPY_DISPOSE: i32 = 1 << 25;
    const BLOCK_HAS_SIGNATURE: i32 = 1 << 30;

    static DESCRIPTOR: Descriptor = Descriptor {
        reserved: 0,
        size: size_of::<Block>(),
        copy: copy_block,
        dispose: dispose_block,
        signature: c"v8@?0".as_ptr(),
    };

    unsafe extern "C" fn invoke_block(block: *const Block) {
        // SAFETY: a block holds a reference to its hook while it lives.
        let hook = unsafe { &*(*block).hook };
        if !hook.fired.swap(true, Ordering::AcqRel) {
            (hook.on_cancel)();
        }
    }

    /// The runtime copied `src` to `dst` (bytes and all): the copy takes a
    /// reference to the hook.
    unsafe extern "C" fn copy_block(_dst: *mut Block, src: *const Block) {
        // SAFETY: `src` holds a reference, so the hook is alive.
        unsafe { Arc::increment_strong_count((*src).hook) };
    }

    /// The runtime frees a copy: its reference goes.
    unsafe extern "C" fn dispose_block(block: *const Block) {
        // SAFETY: taken by `copy_block` for this copy.
        unsafe { Arc::decrement_strong_count((*block).hook) };
    }

    impl Block {
        fn new(hook: &Arc<Hook>) -> Block {
            Block {
                isa: &raw const _NSConcreteStackBlock,
                flags: BLOCK_HAS_COPY_DISPOSE | BLOCK_HAS_SIGNATURE,
                reserved: 0,
                invoke: invoke_block,
                descriptor: &DESCRIPTOR,
                hook: Arc::into_raw(hook.clone()),
            }
        }
    }

    impl Drop for Block {
        fn drop(&mut self) {
            // SAFETY: taken by `Block::new`; the runtime's copies hold
            // references of their own.
            unsafe { Arc::decrement_strong_count(self.hook) };
        }
    }

    /// A published `NSProgress` of a file being downloaded; unpublished on
    /// drop.
    pub(super) struct FileProgress {
        progress: Id,
    }

    impl FileProgress {
        /// Publishes the progress of the file at `path`, `size` bytes long,
        /// cancellable: the cancel calls `on_cancel`.
        pub(super) fn publish(
            path: &Path,
            size: u64,
            on_cancel: Box<dyn Fn() + Send + Sync>,
        ) -> Result<FileProgress, String> {
            let _pool = Pool::new();
            let hook = Arc::new(Hook {
                on_cancel,
                fired: AtomicBool::new(false),
            });
            // SAFETY: Foundation calls with a pool; the progress is owned
            // (alloc, init) and released on drop.
            unsafe {
                let s = path_string(path);
                if s.is_null() {
                    return Err(format!("not a file path: {}", path.display()));
                }
                let url = msg!(Id; class(c"NSURL"), c"fileURLWithPath:", s => Id);
                if url.is_null() {
                    return Err(format!("no file URL for {}", path.display()));
                }
                let progress = msg!(Id; class(c"NSProgress"), c"alloc");
                let progress = msg!(Id; progress, c"initWithParent:userInfo:",
                    null_mut::<c_void>() => Id, null_mut::<c_void>() => Id);
                if progress.is_null() {
                    return Err("cannot make the file progress".into());
                }
                msg!((); progress, c"setKind:", NSProgressKindFile => Id);
                msg!((); progress, c"setUserInfoObject:forKey:",
                    NSProgressFileOperationKindDownloading => Id,
                    NSProgressFileOperationKindKey => Id);
                msg!((); progress, c"setUserInfoObject:forKey:",
                    url => Id, NSProgressFileURLKey => Id);
                msg!((); progress, c"setTotalUnitCount:", units(size) => i64);
                msg!((); progress, c"setCancellable:", 1u8 => u8);
                msg!((); progress, c"setPausable:", 0u8 => u8);
                let block = Block::new(&hook);
                msg!((); progress, c"setCancellationHandler:", &raw const block => *const Block);
                drop(block);
                msg!((); progress, c"publish");
                Ok(FileProgress { progress })
            }
        }
    }

    impl Progress for FileProgress {
        fn advance(&self, done: u64) {
            // SAFETY: NSProgress may be updated from any thread.
            unsafe { msg!((); self.progress, c"setCompletedUnitCount:", units(done) => i64) };
        }

        fn cancelled(&self) -> bool {
            // SAFETY: as above.
            unsafe { msg!(u8; self.progress, c"isCancelled") != 0 }
        }
    }

    impl Drop for FileProgress {
        fn drop(&mut self) {
            let _pool = Pool::new();
            // SAFETY: made by `publish`, not used after.
            unsafe {
                msg!((); self.progress, c"unpublish");
                msg!((); self.progress, c"setCancellationHandler:", null::<Block>() => *const Block);
                msg!((); self.progress, c"release");
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::{Duration, Instant};

        #[test]
        fn a_cancel_calls_the_hook_once() {
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let path = std::env::temp_dir().join(format!(
                "floe-promise-cancel-{}.floe-part",
                std::process::id()
            ));
            let p = {
                let calls = calls.clone();
                FileProgress::publish(
                    &path,
                    10,
                    Box::new(move || {
                        calls.fetch_add(1, Ordering::AcqRel);
                    }),
                )
                .unwrap()
            };
            assert!(!p.cancelled());
            // SAFETY: the progress made above.
            unsafe {
                msg!((); p.progress, c"cancel");
                msg!((); p.progress, c"cancel");
            }
            let at = Instant::now();
            while calls.load(Ordering::Acquire) == 0 && at.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(p.cancelled());
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(calls.load(Ordering::Acquire), 1);
            drop(p);
        }

        #[test]
        fn a_whole_file_takes_its_name() {
            let dir = std::env::temp_dir().join(format!("floe-promise-mac-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let data = vec![7u8; 300_000];
            let r = super::super::fill(
                &dir,
                "a.bin",
                (300_000, &Default::default()),
                &data[..],
                || Ok(()),
                || {},
            );
            let to = r.unwrap();
            assert_eq!(to, dir.join("a.bin"));
            assert_eq!(std::fs::read(&to).unwrap(), data);
            assert!(!dir.join("a.bin.floe-part").exists());
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// Records the progress told; cancelled once `cancel_at` bytes are
    /// done, or once `cancel` is set.
    #[derive(Default)]
    struct Seen {
        told: RefCell<Vec<u64>>,
        cancel_at: Option<u64>,
        cancel: Cell<bool>,
    }

    impl Progress for &Seen {
        fn advance(&self, done: u64) {
            self.told.borrow_mut().push(done);
        }

        fn cancelled(&self) -> bool {
            let last = self.told.borrow().last().copied().unwrap_or(0);
            self.cancel.get() || self.cancel_at.is_some_and(|at| last >= at)
        }
    }

    /// A fresh folder for one test, gone with it.
    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("floe-promise-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Dir(d)
        }

        fn names(&self) -> Vec<String> {
            let mut v: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    /// Nothing known of the file but its name and size.
    const PLAIN: FileMeta = FileMeta {
        modified: None,
        exec: None,
    };

    #[test]
    fn names_as_long_as_they_can_be_leave_room_for_what_is_added() {
        let units = |s: &str| s.encode_utf16().count();
        let file = |p: PathBuf| p.file_name().unwrap().to_str().unwrap().to_string();
        for name in [
            "a".repeat(255),
            format!("{}.txt", "a".repeat(251)),
            format!("{}.txt", "\u{d55c}".repeat(251)),
            // Two units each: never cut in the middle of one.
            format!("{}.txt", "\u{1f600}".repeat(125)),
            format!("a.{}", "b".repeat(253)),
            format!("{}.txt", "a".repeat(242)),
        ] {
            assert_eq!(numbered(&name, 1), name);
            let mut seen = std::collections::HashSet::new();
            for n in [1, 2, 10, MAX_TRIES] {
                let (whole, part) = (
                    numbered(&name, n),
                    file(part_path(Path::new("/x"), &name, n)),
                );
                assert!(units(&whole) <= 255, "{n}: {}", units(&whole));
                assert!(units(&part) <= 255, "{n}: {}", units(&part));
                assert!(part.ends_with(PART_SUFFIX), "{part}");
                assert!(seen.insert(whole) && seen.insert(part), "{name} {n} twice");
            }
        }
        let long = format!("{}.txt", "a".repeat(251));
        assert_eq!(numbered(&long, 2), format!("{} 2.txt", "a".repeat(249)));
    }

    /// Written on Linux too, whose names are as long in bytes.
    #[test]
    fn a_file_with_a_name_as_long_as_it_can_be_is_written() {
        let dir = Dir::new("longest");
        let name = format!("{}.txt", "a".repeat(251));
        for n in [1, 2] {
            let seen = Seen::default();
            let r = fill_with(
                &dir.0,
                &name,
                (3, &PLAIN),
                &b"abc"[..],
                || Ok(()),
                |_| Ok(&seen),
            );
            assert_eq!(r, Ok(dir.0.join(numbered(&name, n))));
        }
        assert_eq!(dir.names().len(), 2);
    }

    #[test]
    fn a_second_name_goes_before_the_extension() {
        assert_eq!(numbered("a.txt", 1), "a.txt");
        assert_eq!(numbered("a.txt", 2), "a 2.txt");
        assert_eq!(numbered("photo 1.jpeg", 12), "photo 1 12.jpeg");
        assert_eq!(numbered("archive.tar.gz", 3), "archive.tar 3.gz");
        assert_eq!(numbered("README", 2), "README 2");
        assert_eq!(numbered(".profile", 2), ".profile 2");
        assert_eq!(
            part_path(Path::new("/x"), "a.txt", 2),
            Path::new("/x/a 2.txt.floe-part")
        );
    }

    #[test]
    fn the_first_free_name_is_taken() {
        let dir = Path::new("/d");
        let busy = [PathBuf::from("/d/a.txt"), PathBuf::from("/d/a 2.txt")];
        assert_eq!(
            free_name(dir, "a.txt", |p| busy.iter().any(|b| b == p)),
            Some(PathBuf::from("/d/a 3.txt"))
        );
        assert_eq!(
            free_name(dir, "b.txt", |_| false),
            Some(PathBuf::from("/d/b.txt"))
        );
        assert_eq!(free_name(dir, "c", |_| true), None);
    }

    #[test]
    fn only_plain_names_pass() {
        for bad in ["", ".", "..", "a/b", "../x", "/etc", "a\0b"] {
            assert!(checked_name(bad).is_err(), "{bad:?}");
        }
        for good in ["a b.txt", "..x", "x..", ".hidden", "naïve: ok"] {
            assert!(checked_name(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn units_and_steps() {
        assert_eq!(units(0), 0);
        assert_eq!(units(5 << 30), 5 << 30);
        assert_eq!(units(u64::MAX), i64::MAX);
        assert_eq!(report_step(0), MIN_STEP);
        assert_eq!(report_step(10 << 20), MIN_STEP);
        assert_eq!(report_step(10 << 30), (10 << 30) / 1000);
    }

    #[test]
    fn a_whole_file_takes_its_name_and_reports_up_to_its_size() {
        let dir = Dir::new("whole");
        let src = data(CHUNK * 4 + 5);
        let size = src.len() as u64;
        let seen = Seen::default();
        let shown = RefCell::new(None);
        let r = fill_with(
            &dir.0,
            "a.bin",
            (size, &PLAIN),
            &src[..],
            || Ok(()),
            |p| {
                assert!(p.exists());
                *shown.borrow_mut() = Some(p.to_path_buf());
                Ok(&seen)
            },
        );
        assert_eq!(r, Ok(dir.0.join("a.bin")));
        assert_eq!(shown.into_inner(), Some(dir.0.join("a.bin.floe-part")));
        assert_eq!(fs::read(dir.0.join("a.bin")).unwrap(), src);
        assert_eq!(dir.names(), ["a.bin"]);
        let told = seen.told.into_inner();
        assert_eq!(told.last(), Some(&size));
        assert!(told.windows(2).all(|w| w[0] < w[1]), "{told:?}");
        assert!(told.len() >= 4, "{told:?}");
    }

    #[test]
    fn an_empty_file_is_made_too() {
        let dir = Dir::new("empty");
        let seen = Seen::default();
        let r = fill_with(&dir.0, "e", (0, &PLAIN), &[][..], || Ok(()), |_| Ok(&seen));
        assert_eq!(r, Ok(dir.0.join("e")));
        assert_eq!(fs::read(dir.0.join("e")).unwrap(), b"");
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let dir = Dir::new("taken");
        fs::write(dir.0.join("a.txt"), b"old").unwrap();
        fs::write(dir.0.join("a.txt.floe-part"), b"other").unwrap();
        let seen = Seen::default();
        let shown = RefCell::new(None);
        let r = fill_with(
            &dir.0,
            "a.txt",
            (3, &PLAIN),
            &b"new"[..],
            || Ok(()),
            |p| {
                *shown.borrow_mut() = Some(p.to_path_buf());
                Ok(&seen)
            },
        );
        assert_eq!(r, Ok(dir.0.join("a 2.txt")));
        assert_eq!(shown.into_inner(), Some(dir.0.join("a 2.txt.floe-part")));
        assert_eq!(fs::read(dir.0.join("a.txt")).unwrap(), b"old");
        assert_eq!(fs::read(dir.0.join("a.txt.floe-part")).unwrap(), b"other");
        assert_eq!(fs::read(dir.0.join("a 2.txt")).unwrap(), b"new");
        assert_eq!(dir.names(), ["a 2.txt", "a.txt", "a.txt.floe-part"]);
    }

    #[test]
    fn a_bad_checksum_leaves_nothing() {
        let dir = Dir::new("bad");
        let seen = Seen::default();
        let r = fill_with(
            &dir.0,
            "a.txt",
            (3, &PLAIN),
            &b"abc"[..],
            || Err("SHA-256 differs".into()),
            |_| Ok(&seen),
        );
        assert_eq!(r, Err("SHA-256 differs".to_string()));
        assert!(dir.names().is_empty());
    }

    #[test]
    fn a_short_or_long_file_fails_before_the_verdict() {
        for (sent, msg) in [
            (&b"ab"[..], "2 of 3 bytes came"),
            (&b"abcd"[..], "more than"),
        ] {
            let dir = Dir::new(if sent.len() == 2 { "short" } else { "long" });
            let seen = Seen::default();
            let asked = Cell::new(false);
            let r = fill_with(
                &dir.0,
                "a.txt",
                (3, &PLAIN),
                sent,
                || {
                    asked.set(true);
                    Ok(())
                },
                |_| Ok(&seen),
            );
            assert!(r.as_ref().is_err_and(|e| e.contains(msg)), "{r:?}");
            assert!(!asked.get());
            assert!(dir.names().is_empty());
        }
    }

    #[test]
    fn a_receive_error_leaves_nothing() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("connection reset"))
            }
        }
        let dir = Dir::new("broken");
        let seen = Seen::default();
        let r = fill_with(
            &dir.0,
            "a.txt",
            (3, &PLAIN),
            Broken,
            || Ok(()),
            |_| Ok(&seen),
        );
        assert!(
            r.as_ref().is_err_and(|e| e.contains("connection reset")),
            "{r:?}"
        );
        assert!(dir.names().is_empty());
    }

    #[test]
    fn a_cancel_stops_the_file_and_leaves_nothing() {
        let dir = Dir::new("cancel");
        let src = data(CHUNK * 4);
        let seen = Seen {
            cancel_at: Some(CHUNK as u64),
            ..Seen::default()
        };
        let asked = Cell::new(false);
        let r = fill_with(
            &dir.0,
            "a.bin",
            (src.len() as u64, &PLAIN),
            &src[..],
            || {
                asked.set(true);
                Ok(())
            },
            |_| Ok(&seen),
        );
        assert_eq!(r, Err(CANCELLED.to_string()));
        assert!(!asked.get());
        assert!(seen.told.borrow().len() < 4);
        assert!(dir.names().is_empty());
    }

    #[test]
    fn a_cancel_while_waiting_for_the_verdict_counts() {
        let dir = Dir::new("late");
        let seen = Seen::default();
        let r = fill_with(
            &dir.0,
            "a.txt",
            (3, &PLAIN),
            &b"abc"[..],
            || {
                seen.cancel.set(true);
                Ok(())
            },
            |_| Ok(&seen),
        );
        assert_eq!(r, Err(CANCELLED.to_string()));
        assert_eq!(*seen.told.borrow(), [3]);
        assert!(dir.names().is_empty());
    }

    #[test]
    fn a_progress_that_cannot_be_shown_leaves_nothing() {
        let dir = Dir::new("noshow");
        let r = fill_with::<&Seen>(
            &dir.0,
            "a.txt",
            (3, &PLAIN),
            &b"abc"[..],
            || Ok(()),
            |_| Err("no progress".into()),
        );
        assert_eq!(r, Err("no progress".to_string()));
        assert!(dir.names().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_whole_file_has_the_time_and_runs_as_at_its_source_not_before() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new("meta");
        let meta = FileMeta {
            modified: Some((-86_400, 123_456_000)),
            exec: Some(true),
        };
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let part = dir.0.join("run.sh.floe-part");
        let seen = Seen::default();
        let r = fill_with(
            &dir.0,
            "run.sh",
            (3, &meta),
            &b"abc"[..],
            || {
                assert_eq!(mode(&part) & 0o111, 0, "not checked yet");
                Ok(())
            },
            |_| Ok(&seen),
        );
        let to = r.unwrap();
        assert_eq!(mode(&to) & 0o7100, 0o100);
        let at = fs::metadata(&to).unwrap().modified().unwrap();
        assert_eq!(Some(at), meta::modified(&meta));
    }

    #[test]
    fn a_bad_name_makes_nothing() {
        let dir = Dir::new("name");
        let seen = Seen::default();
        let r = fill_with(
            &dir.0,
            "../a",
            (3, &PLAIN),
            &b"abc"[..],
            || Ok(()),
            |_| Ok(&seen),
        );
        assert!(r.is_err());
        assert!(dir.names().is_empty());
    }
}
