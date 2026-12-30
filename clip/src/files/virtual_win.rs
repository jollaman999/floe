//! Virtual files on Windows: files offered to another program by name and
//! size before they are all in, and read while they come.
//!
//! [`descriptor`] makes the `FileGroupDescriptorW` of a copy's entries
//! (names with their sub-folders, sizes, folders). On Windows, `Offered`
//! is an `IDataObject` that offers formats as memory and, given
//! `Contents`, `FileContents`: an `IStream` per file that reads it while
//! it comes ([`super::stream::Reader`]). With `FileContents` the object
//! answers `IDataObjectAsyncCapability`, so a target such as Explorer can
//! take the files at once and copy them in the background with its own
//! progress window; `Offered::started` and `Offered::ended` tell whether
//! it began and finished that. The streams are served from the process's
//! multithreaded apartment, not from the thread that made the object: a
//! read waits for bytes still to come, and that thread runs the clipboard
//! window, whose messages other programs wait for. A file drag and the
//! clipboard both offer files so. Programs that take only paths do not
//! take such files.
//!
//! Given `Contents::paths` instead, the object offers the files by path
//! (placeholders, see [`super::cloud_win`]) as memory formats, and answers
//! `IDataObjectAsyncCapability` all the same. Either way, a target that
//! ends its background copy with a failure (the user cancelled it there)
//! gives the copy up ([`super::stream::Feed::give_up`]).

use super::{Entry, meta};

/// Size of a packed `FILEDESCRIPTORW`, and where its fields are.
const DESCRIPTOR: usize = 592;
const AT_ATTRIBUTES: usize = 36;
const AT_WRITTEN: usize = 56;
const AT_SIZE_HIGH: usize = 64;
const AT_SIZE_LOW: usize = 68;
const AT_NAME: usize = 72;
/// UTF-16 units in `cFileName`, the closing NUL included.
const NAME_MAX: usize = 260;
const FD_ATTRIBUTES: u32 = 0x4;
const FD_WRITESTIME: u32 = 0x20;
const FD_FILESIZE: u32 = 0x40;
const FD_PROGRESSUI: u32 = 0x4000;
const FD_UNICODE: u32 = 0x8000_0000;
const ATTRIBUTE_DIRECTORY: u32 = 0x10;
const ATTRIBUTE_NORMAL: u32 = 0x80;

/// The `FileGroupDescriptorW` of `entries`: each with its path under the
/// drop folder (`\` between parts), its 64-bit size, when it was changed
/// last if known, and folders marked as such. An error when a path does not
/// fit `cFileName`.
pub fn descriptor(entries: &[Entry]) -> Result<Vec<u8>, String> {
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
        let written = meta::filetime(&e.meta);
        let flags = flags | written.map_or(0, |_| FD_WRITESTIME);
        // The low half first, as in a FILETIME.
        d[AT_WRITTEN..AT_WRITTEN + 8].copy_from_slice(&written.unwrap_or(0).to_le_bytes());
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

/// `TYMED_HGLOBAL` and `TYMED_ISTREAM`, the media of stored formats.
const TYMED_MEMORY: u32 = 0x1;
const TYMED_STREAM: u32 = 0x4;

/// How a format another program stored with `SetData` goes back to a
/// `GetData` that takes the media `tymed` (`TYMED_*` bits), whichever
/// medium it came in: as memory when it takes that, else as a stream. The
/// shell's drag image helper stores `DragContext` as a stream.
#[derive(Debug, PartialEq, Eq)]
enum Medium {
    Memory,
    Stream,
}

fn medium_for(tymed: u32) -> Option<Medium> {
    if tymed & TYMED_MEMORY != 0 {
        Some(Medium::Memory)
    } else if tymed & TYMED_STREAM != 0 {
        Some(Medium::Stream)
    } else {
        None
    }
}

/// All a stream holds, read with `read` (the bytes it put in the buffer,
/// 0 at the end, `None` on an error), or `None` when it fails or holds
/// more than `max` bytes.
fn read_all(mut read: impl FnMut(&mut [u8]) -> Option<usize>, max: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match read(&mut buf)? {
            0 => return Some(out),
            n => {
                if out.len() + n > max {
                    return None;
                }
                out.extend_from_slice(&buf[..n.min(buf.len())]);
            }
        }
    }
}

#[cfg(windows)]
pub use imp::{AddRef, Contents, Log, Offered, QueryInterface, query};

#[cfg(windows)]
mod imp {
    use std::any::Any;
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::fmt;
    use std::io::{self, Read, Seek, SeekFrom};
    use std::mem::{offset_of, size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, mpsc};
    use std::thread;

    use windows_sys::Win32::Foundation::{
        DATA_S_SAMEFORMATETC, DV_E_FORMATETC, DV_E_LINDEX, E_FAIL, E_INVALIDARG, E_NOINTERFACE,
        E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, GlobalFree, OLE_E_ADVISENOTSUPPORTED, S_FALSE, S_OK,
        STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, STG_E_INVALIDPOINTER, STG_E_READFAULT,
    };
    use windows_sys::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemAlloc, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, STATFLAG_NONAME, STATSTG,
        STGM_READ, STGMEDIUM, STGTY_STREAM, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
        TYMED_HGLOBAL, TYMED_ISTREAM,
    };
    use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows_sys::Win32::System::Ole::ReleaseStgMedium;
    use windows_sys::Win32::UI::Shell::{
        CFSTR_FILECONTENTS, FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE, FD_WRITESTIME,
        FILEDESCRIPTORW, SHCreateMemStream, SHCreateStdEnumFmtEtc,
    };
    use windows_sys::core::{BOOL, GUID, HRESULT};

    use super::{Medium, medium_for, read_all};
    use crate::files::lock;
    use crate::files::stream::{Feed, Reader};

    /// Where a log line goes.
    pub type Log = fn(fmt::Arguments<'_>);

    const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
    const IID_IDATAOBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
    const IID_IDATAOBJECTASYNC: GUID = GUID::from_u128(0x3d8b0590_f691_11d2_8ea9_006097df5bd4);
    const IID_ISEQUENTIALSTREAM: GUID = GUID::from_u128(0x0c733a30_2a1c_11ce_ade5_00aa0044773d);
    const IID_ISTREAM: GUID = GUID::from_u128(0x0000000c_0000_0000_c000_000000000046);
    const CLSID_STD_GLOBAL_INTERFACE_TABLE: GUID =
        GUID::from_u128(0x00000323_0000_0000_c000_000000000046);
    const IID_IGLOBALINTERFACETABLE: GUID = GUID::from_u128(0x00000146_0000_0000_c000_000000000046);
    /// Largest format another program may store with `SetData`.
    const SET_DATA_MAX: usize = 16 << 20;
    const VARIANT_TRUE: BOOL = -1;
    /// `HRESULT_FROM_WIN32(ERROR_TIMEOUT)`.
    const E_TIMEOUT: HRESULT = 0x8007_05b4_u32 as HRESULT;

    // The layout `super::descriptor` writes by hand.
    const _: () = {
        assert!(size_of::<FILEDESCRIPTORW>() == super::DESCRIPTOR);
        assert!(offset_of!(FILEDESCRIPTORW, dwFileAttributes) == super::AT_ATTRIBUTES);
        assert!(offset_of!(FILEDESCRIPTORW, ftLastWriteTime) == super::AT_WRITTEN);
        assert!(FD_WRITESTIME as u32 == super::FD_WRITESTIME);
        assert!(offset_of!(FILEDESCRIPTORW, nFileSizeHigh) == super::AT_SIZE_HIGH);
        assert!(offset_of!(FILEDESCRIPTORW, nFileSizeLow) == super::AT_SIZE_LOW);
        assert!(offset_of!(FILEDESCRIPTORW, cFileName) == super::AT_NAME);
        assert!(FD_ATTRIBUTES as u32 == super::FD_ATTRIBUTES);
        assert!(FD_FILESIZE as u32 == super::FD_FILESIZE);
        assert!(FD_PROGRESSUI as u32 == super::FD_PROGRESSUI);
        assert!(FD_UNICODE as u32 == super::FD_UNICODE);
        assert!(TYMED_HGLOBAL as u32 == super::TYMED_MEMORY);
        assert!(TYMED_ISTREAM as u32 == super::TYMED_STREAM);
    };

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

    /// All of the `IStream` `stream` from its start, through its table;
    /// `None` when it fails or holds more than [`SET_DATA_MAX`] bytes.
    ///
    /// # Safety
    /// `stream` is a live `IStream`.
    unsafe fn read_stream(stream: *mut c_void) -> Option<Vec<u8>> {
        // SAFETY: as the caller says; `IStream::Read` is fourth in the
        // table and `IStream::Seek` sixth.
        unsafe {
            let vtable = *(stream as *const *const usize);
            let read: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                u32,
                *mut u32,
            ) -> HRESULT = std::mem::transmute(*vtable.add(3));
            let seek: unsafe extern "system" fn(*mut c_void, i64, u32, *mut u64) -> HRESULT =
                std::mem::transmute(*vtable.add(5));
            if seek(stream, 0, STREAM_SEEK_SET as u32, null_mut()) < 0 {
                return None;
            }
            read_all(
                |buf| {
                    let mut n = 0u32;
                    let hr = read(
                        stream,
                        buf.as_mut_ptr() as *mut c_void,
                        buf.len() as u32,
                        &mut n,
                    );
                    (hr >= 0).then_some(n as usize)
                },
                SET_DATA_MAX,
            )
        }
    }

    /// One reference to a data object of files (see the module comment),
    /// given up when dropped. The object lives on while others hold it.
    pub struct Offered(*mut c_void);

    impl Offered {
        /// A data object offering `offered` (format, bytes) as memory and,
        /// with `contents`, its files as `FileContents` streams. Its calls
        /// must come on this thread, an OLE single-threaded apartment that
        /// runs its messages until the target is done; the streams are
        /// served from the multithreaded apartment. Log lines start with
        /// `tag`.
        pub fn new(
            offered: Vec<(u16, Vec<u8>)>,
            contents: Option<Contents>,
            tag: &'static str,
            log: Log,
        ) -> Offered {
            Offered(DataObject::create(offered, contents, tag, log) as *mut c_void)
        }

        /// The `IDataObject`, without a reference of its own.
        pub fn as_raw(&self) -> *mut c_void {
            self.0
        }

        /// The target started reading in the background (`StartOperation`).
        pub fn started(&self) -> bool {
            // SAFETY: alive while this reference is.
            unsafe { DataObject::this(self.0) }
                .started
                .load(Ordering::SeqCst)
        }

        /// The target is done reading in the background (`EndOperation`).
        pub fn ended(&self) -> bool {
            // SAFETY: alive while this reference is.
            unsafe { DataObject::this(self.0) }
                .ended
                .load(Ordering::SeqCst)
        }

        /// Something other than this holds a reference to the object.
        pub fn shared(&self) -> bool {
            // SAFETY: alive while this reference is.
            unsafe { DataObject::this(self.0) }
                .refs
                .load(Ordering::SeqCst)
                > 1
        }
    }

    impl Drop for Offered {
        fn drop(&mut self) {
            // SAFETY: the reference `new` made.
            unsafe { DataObject::release(self.0) };
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn same_guid(a: &GUID, b: &GUID) -> bool {
        a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
    }

    /// `IUnknown::QueryInterface`, as in a vtable.
    pub type QueryInterface =
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
    /// `IUnknown::AddRef` and `Release`, as in a vtable.
    pub type AddRef = unsafe extern "system" fn(*mut c_void) -> u32;

    /// `out` = `this` with a reference added, when `riid` is IUnknown or `iid`.
    ///
    /// # Safety
    ///
    /// `this` is a live COM object whose `add_ref` is `add_ref`; `riid` and
    /// `out` are null or valid, as COM passes them.
    pub unsafe fn query(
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

    // --- The multithreaded apartment -----------------------------------------

    /// `IGlobalInterfaceTable`, as in its vtable.
    #[repr(C)]
    struct TableVtbl {
        query_interface: QueryInterface,
        add_ref: AddRef,
        release: AddRef,
        register:
            unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *mut u32) -> HRESULT,
        revoke: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
        get: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> HRESULT,
    }

    /// What the thread of the multithreaded apartment does.
    enum Job {
        /// Puts the `IStream` at this address in the table, from that
        /// apartment, and answers where.
        Register(usize, mpsc::Sender<Result<u32, HRESULT>>),
        /// Takes it out again.
        Revoke(u32),
    }

    /// A thread of the process's multithreaded apartment, kept to the end
    /// of the process, and the global interface table.
    struct Mta {
        jobs: mpsc::Sender<Job>,
        table: usize,
    }

    static MTA: OnceLock<Result<Mta, HRESULT>> = OnceLock::new();

    /// The table's functions.
    ///
    /// # Safety
    /// `table` is the global interface table.
    unsafe fn table_vtbl<'a>(table: *mut c_void) -> &'a TableVtbl {
        // SAFETY: as the caller says; its first field is its vtable.
        unsafe { &**(table as *const *const TableVtbl) }
    }

    fn mta() -> Result<&'static Mta, HRESULT> {
        MTA.get_or_init(start_mta).as_ref().map_err(|hr| *hr)
    }

    fn start_mta() -> Result<Mta, HRESULT> {
        let (ready_tx, ready) = mpsc::channel();
        let (jobs, todo) = mpsc::channel::<Job>();
        let _ = thread::Builder::new()
            .name("clip-mta".into())
            .spawn(move || {
                // SAFETY: once on this thread, which is never uninitialized:
                // the apartment stays while streams are served from it.
                let table = unsafe {
                    let hr = CoInitializeEx(null(), COINIT_MULTITHREADED as u32);
                    if hr < 0 {
                        let _ = ready_tx.send(Err(hr));
                        return;
                    }
                    let mut table = null_mut();
                    let hr = CoCreateInstance(
                        &CLSID_STD_GLOBAL_INTERFACE_TABLE,
                        null_mut(),
                        CLSCTX_INPROC_SERVER,
                        &IID_IGLOBALINTERFACETABLE,
                        &mut table,
                    );
                    if hr < 0 {
                        let _ = ready_tx.send(Err(hr));
                        return;
                    }
                    table
                };
                let _ = ready_tx.send(Ok(table as usize));
                // SAFETY: the table just made, kept to the end.
                let vtbl = unsafe { table_vtbl(table) };
                for job in todo {
                    match job {
                        Job::Register(stream, answer) => {
                            let mut cookie = 0u32;
                            // SAFETY: a live stream; the table takes a
                            // reference of its own.
                            let hr = unsafe {
                                (vtbl.register)(
                                    table,
                                    stream as *mut c_void,
                                    &IID_ISTREAM,
                                    &mut cookie,
                                )
                            };
                            let _ = answer.send(if hr < 0 { Err(hr) } else { Ok(cookie) });
                        }
                        Job::Revoke(cookie) => {
                            // SAFETY: a cookie `register` gave.
                            unsafe { (vtbl.revoke)(table, cookie) };
                        }
                    }
                }
            })
            .map_err(|_| E_FAIL)?;
        let table = ready.recv().map_err(|_| E_FAIL)??;
        Ok(Mta { jobs, table })
    }

    /// `stream` (an `IStream` with a reference for the caller, given up
    /// here) served from the multithreaded apartment: a reference to it for
    /// this thread. Other programs' calls then reach it on threads of that
    /// apartment, and one waiting for bytes holds up no other.
    ///
    /// # Safety
    /// `stream` is a live [`Stream`] no apartment has had yet.
    unsafe fn in_mta(stream: *mut c_void) -> Result<*mut c_void, HRESULT> {
        let hosted = (|| {
            let mta = mta()?;
            let (answer, answered) = mpsc::channel();
            mta.jobs
                .send(Job::Register(stream as usize, answer))
                .map_err(|_| E_FAIL)?;
            let cookie = answered.recv().map_err(|_| E_FAIL)??;
            let table = mta.table as *mut c_void;
            let mut here = null_mut();
            // SAFETY: the table, and a cookie it gave.
            let hr = unsafe { (table_vtbl(table).get)(table, cookie, &IID_ISTREAM, &mut here) };
            let _ = mta.jobs.send(Job::Revoke(cookie));
            if hr < 0 { Err(hr) } else { Ok(here) }
        })();
        // SAFETY: the caller's reference; the table or `here` hold others.
        unsafe { Stream::release(stream) };
        hosted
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

    /// The files of `feed` read in the background: as `FileContents` of
    /// virtual files, an `IStream` per file by its index in the
    /// `FileGroupDescriptorW`; or by the paths offered as memory.
    pub struct Contents {
        /// `FileContents`, when the files are offered as streams.
        format: Option<u16>,
        feed: Arc<Feed>,
        /// Kept while the data object lives.
        _held: Option<Box<dyn Any>>,
    }

    impl Contents {
        /// The `FileContents` of the files of `feed`; an error when the
        /// format cannot be had.
        pub fn new(feed: Arc<Feed>) -> Result<Contents, String> {
            Ok(Contents {
                format: Some(format(CFSTR_FILECONTENTS)?),
                feed,
                _held: None,
            })
        }

        /// The files of `feed` offered by their paths, which stay while
        /// `held` does: no `FileContents`.
        pub fn paths(feed: Arc<Feed>, held: Box<dyn Any>) -> Contents {
            Contents {
                format: None,
                feed,
                _held: Some(held),
            }
        }

        pub fn feed(&self) -> &Arc<Feed> {
            &self.feed
        }
    }

    /// The offered files, as memory formats, and as streams when
    /// `contents`. Other programs' calls reach it on the thread that made it
    /// only (COM marshals them there).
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
        /// What the log lines start with.
        tag: &'static str,
        log: Log,
    }

    impl DataObject {
        fn create(
            offered: Vec<(u16, Vec<u8>)>,
            contents: Option<Contents>,
            tag: &'static str,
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
                tag,
                log,
            }))
        }

        /// The `FileContents` format `format` asks for, if it does.
        fn contents_of(&self, format: &FORMATETC) -> Option<&Contents> {
            self.contents.as_ref().filter(|c| {
                c.format == Some(format.cfFormat)
                    && format.tymed & TYMED_ISTREAM as u32 != 0
                    && format.dwAspect == DVASPECT_CONTENT
            })
        }

        /// The stream of file `index` of `c`, served from the
        /// multithreaded apartment ([`in_mta`]), with a reference for the
        /// caller; `DV_E_LINDEX` when there is no such file.
        fn stream(&self, c: &Contents, index: i32) -> Result<*mut c_void, HRESULT> {
            let index = usize::try_from(index).map_err(|_| DV_E_LINDEX)?;
            let reader = c.feed.reader(index).map_err(|_| DV_E_LINDEX)?;
            let name = c.feed.entries()[index]
                .name
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned();
            let stream = Stream::create(reader, name, self.tag, self.log) as *mut c_void;
            // SAFETY: just made, with the one reference handed over.
            unsafe { in_mta(stream) }.inspect_err(|hr| {
                (self.log)(format_args!(
                    "{}: serving file {index} from the multithreaded apartment failed: {hr:#010x}",
                    self.tag
                ))
            })
        }

        unsafe fn this<'a>(p: *mut c_void) -> &'a DataObject {
            // SAFETY: the pointer `create` handed out, alive while referenced.
            unsafe { &*(p as *const DataObject) }
        }

        /// The bytes for `format`, if it asks for memory of a format here.
        fn find(&self, format: &FORMATETC) -> Option<Vec<u8>> {
            if medium_for(format.tymed) != Some(Medium::Memory) {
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

        /// The bytes stored for `format`, if it asks for them as a stream
        /// only.
        fn find_stream(&self, format: &FORMATETC) -> Option<Vec<u8>> {
            if medium_for(format.tymed) != Some(Medium::Stream) {
                return None;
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
                    let stream = match me.stream(c, (*format).lindex) {
                        Ok(s) => s,
                        Err(hr) => return hr,
                    };
                    let m = &mut *medium;
                    *m = zeroed();
                    m.tymed = TYMED_ISTREAM as u32;
                    m.u.pstm = stream;
                    return S_OK;
                }
                if let Some(bytes) = me.find_stream(&*format) {
                    let Ok(len) = u32::try_from(bytes.len()) else {
                        return E_OUTOFMEMORY;
                    };
                    let stream = SHCreateMemStream(bytes.as_ptr(), len);
                    if stream.is_null() {
                        return E_OUTOFMEMORY;
                    }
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
            if me.contents_of(format).is_some()
                || me.find(format).is_some()
                || me.find_stream(format).is_some()
            {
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
            // SAFETY: checked for null; the memory is read between lock and
            // unlock, a stream through its own table, and the medium is
            // released here when the caller gave it away.
            unsafe {
                let f = &*format;
                let m = &*medium;
                let mut bytes = None;
                if m.tymed == TYMED_HGLOBAL as u32 && f.tymed & TYMED_HGLOBAL as u32 != 0 {
                    let h = m.u.hGlobal;
                    let size = GlobalSize(h);
                    if size <= SET_DATA_MAX {
                        let p = GlobalLock(h);
                        if !p.is_null() {
                            bytes = Some(std::slice::from_raw_parts(p as *const u8, size).to_vec());
                            GlobalUnlock(h);
                        }
                    }
                } else if m.tymed == TYMED_ISTREAM as u32
                    && f.tymed & TYMED_ISTREAM as u32 != 0
                    && !m.u.pstm.is_null()
                {
                    bytes = read_stream(m.u.pstm as *mut c_void);
                } else {
                    return E_NOTIMPL;
                }
                // Failing, it stays the caller's to release.
                let Some(bytes) = bytes else {
                    return E_OUTOFMEMORY;
                };
                if release != 0 {
                    ReleaseStgMedium(medium as *mut STGMEDIUM);
                }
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
                    .chain(
                        me.contents
                            .as_ref()
                            .and_then(|c| c.format)
                            .map(|cf| (cf, TYMED_ISTREAM)),
                    )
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
            let me = unsafe { Self::this(this) };
            me.started.store(true, Ordering::SeqCst);
            if let Some(c) = &me.contents {
                c.feed.read_begins();
            }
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
                        "{}: the target read the files to the end",
                        me.tag
                    ));
                } else {
                    (me.log)(format_args!(
                        "{}: the target stopped reading the files: {result:#010x}",
                        me.tag
                    ));
                    if let Some(c) = &me.contents {
                        c.feed.give_up();
                    }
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

    /// One virtual file, read while it comes. Served from the
    /// multithreaded apartment ([`in_mta`]): its calls may come on any of
    /// its threads, at once.
    #[repr(C)]
    struct Stream {
        vtbl: *const StreamVtbl,
        refs: AtomicU32,
        reader: Mutex<Reader>,
        /// The size the file will have, for `Stat`.
        size: u64,
        /// The file's own name, for `Stat`.
        name: String,
        tag: &'static str,
        log: Log,
        /// A failed read was logged.
        told: AtomicBool,
    }

    impl Stream {
        fn create(reader: Reader, name: String, tag: &'static str, log: Log) -> *mut Stream {
            Box::into_raw(Box::new(Stream {
                vtbl: &STREAM_VTBL,
                refs: AtomicU32::new(1),
                size: reader.size(),
                reader: Mutex::new(reader),
                name,
                tag,
                log,
                told: AtomicBool::new(false),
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
            let mut r = lock(&me.reader);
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
            if !done.is_null() {
                // SAFETY: checked for null.
                unsafe { *done = n as u32 };
            }
            match failed {
                // What came before the error goes out; the next read fails.
                Some(_) if n > 0 => S_OK,
                Some(e) => {
                    if !me.told.swap(true, Ordering::SeqCst) {
                        (me.log)(format_args!(
                            "{}: reading {}: {e}",
                            me.tag,
                            r.path().display()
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
            match lock(&unsafe { Self::this(this) }.reader).seek(to) {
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
                st.cbSize = me.size;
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
    use crate::files::stream::tests::{file, folder};

    #[test]
    fn stored_formats_go_back_as_memory_else_as_a_stream() {
        assert_eq!(medium_for(TYMED_MEMORY), Some(Medium::Memory));
        assert_eq!(
            medium_for(TYMED_MEMORY | TYMED_STREAM),
            Some(Medium::Memory)
        );
        assert_eq!(medium_for(TYMED_STREAM), Some(Medium::Stream));
        assert_eq!(medium_for(0x2), None, "a file name only");
        assert_eq!(medium_for(0), None);
    }

    /// A reader of `data` in pieces of at most `piece` bytes, failing
    /// after `fail_after` calls.
    fn pieces(
        data: &[u8],
        piece: usize,
        fail_after: usize,
    ) -> impl FnMut(&mut [u8]) -> Option<usize> + '_ {
        let mut at = 0;
        let mut calls = 0;
        move |buf| {
            calls += 1;
            if calls > fail_after {
                return None;
            }
            let n = piece.min(buf.len()).min(data.len() - at);
            buf[..n].copy_from_slice(&data[at..at + n]);
            at += n;
            Some(n)
        }
    }

    #[test]
    fn a_stored_stream_is_read_to_its_end() {
        let data: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
        assert_eq!(
            read_all(pieces(&data, 3000, 99), 1 << 20),
            Some(data.clone())
        );
        assert_eq!(
            read_all(pieces(&data, 5000, 99), 1 << 20),
            Some(data.clone())
        );
        assert_eq!(read_all(pieces(&[], 10, 99), 16), Some(Vec::new()));
        assert_eq!(
            read_all(pieces(&data, 3000, 99), 10_000),
            Some(data.clone())
        );
        assert_eq!(read_all(pieces(&data, 3000, 99), 9_999), None, "too long");
        assert_eq!(read_all(pieces(&data, 3000, 2), 1 << 20), None, "failed");
    }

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
    fn the_descriptor_says_when_a_file_was_changed_if_known() {
        let mut dated = file("a", 1);
        dated.meta.modified = Some((4_102_444_800, 700));
        let b = descriptor(&[dated, file("b", 1)]).unwrap();
        let d: Vec<&[u8]> = b[4..].chunks(DESCRIPTOR).collect();
        assert_eq!(u32_at(d[0], 0) & FD_WRITESTIME, FD_WRITESTIME);
        let at = |d: &[u8]| u64::from_le_bytes(d[AT_WRITTEN..AT_WRITTEN + 8].try_into().unwrap());
        assert_eq!(at(d[0]), 157_469_184_000_000_007);
        assert_eq!((u32_at(d[1], 0) & FD_WRITESTIME, at(d[1])), (0, 0));
    }

    #[test]
    fn a_path_too_long_for_a_descriptor_is_refused() {
        let fits = "x".repeat(NAME_MAX - 1);
        assert!(descriptor(&[file(&fits, 1)]).is_ok());
        let long = "x".repeat(NAME_MAX);
        assert!(descriptor(&[file(&long, 1)]).is_err());
    }
}
