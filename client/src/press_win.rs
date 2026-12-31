//! `InputInjector` (Windows 10 1607 and later) for the presses of a mouse
//! button that [`crate::press`] picks.
//!
//! `windows-sys` has no Windows Runtime, so the few interfaces it takes are
//! written down here, in the order of `Windows.UI.Input.Preview.Injection`'s
//! metadata. Everything is made once, ahead of the first press; whatever is
//! missing leaves the presses to `SendInput`.
//!
//! It is called on the thread that puts the rest of the input in. One of its
//! own would have to be waited for, and with every processor taken gets its
//! turn hundreds of milliseconds late, while those that inject go first (see
//! [`proto::prio`]). The calls leave no window on the thread: those of the
//! input helper that inject still go from desktop to desktop.
//!
//! The input helper runs as SYSTEM, and is not to load what a user names.
//! The runtime looks a class up where a user may have a say, too; the helper
//! reads which library has it from the part of the registry only
//! administrators write to, and loads that from System32 alone.

use std::ffi::{OsStr, c_void};
use std::ptr::{NonNull, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
use windows_sys::core::{GUID, HRESULT};

use crate::press::{Presses, Went};

/// For tests: every press goes in with `SendInput` unless this is `on` or
/// `unraised`. With `unraised`, those of the input helper still do where a
/// window above the user's integrity level is in front or under the cursor.
///
/// Off, as it loses presses. Measured: one put in up to 24 ms after the window
/// under the cursor came up, moved there or grew often came to no window,
/// though the system had the button down. `SendInput`'s all came once the
/// window was seen to be up. A look at the window first does not help: it may
/// come up between that and the press.
const SWITCH: &str = "FLOE_INPUT_INJECTOR";
/// How long it may take to make one, while the client starts.
const MADE_WITHIN: Duration = Duration::from_secs(2);
/// How long a button is waited for once the call for it returned: many times
/// the longest measured.
const COMES_WITHIN: Duration = Duration::from_millis(100);
/// Between two looks whether it did, at first and after [`SOON`].
const LOOK: Duration = Duration::from_micros(200);
const LOOK_LATER: Duration = Duration::from_millis(1);
const SOON: Duration = Duration::from_millis(5);

/// The buttons by number: the virtual key, and what
/// `InjectedInputMouseOptions` calls its press and release, with the data.
const BUTTONS: [(u16, u32, u32, u32); 5] = [
    (VK_LBUTTON, 0x2, 0x4, 0),
    (VK_RBUTTON, 0x8, 0x10, 0),
    (VK_MBUTTON, 0x20, 0x40, 0),
    (VK_XBUTTON1, 0x80, 0x100, 1),
    (VK_XBUTTON2, 0x80, 0x100, 2),
];

/// What the process's injectors were used for: what one pressed, the system
/// keeps in mind for the next (see [`Presses`]).
static PRESSES: Mutex<Presses> = Mutex::new(Presses::NONE);

pub fn presses() -> Presses {
    PRESSES.lock().unwrap_or_else(|e| e.into_inner()).again()
}

pub fn keep(presses: Presses) {
    *PRESSES.lock().unwrap_or_else(|e| e.into_inner()) = presses;
}

/// Whether the system would tell that `button` goes down now: it is up. It
/// tells of the physical buttons; which one a press is with the two swapped
/// is not known here, so then it does not.
pub fn tells(button: u8) -> bool {
    !swapped() && !is_down(button)
}

/// Whether the system says that `button` is down.
pub fn came(button: u8) -> bool {
    !swapped() && is_down(button)
}

fn swapped() -> bool {
    // SAFETY: a plain call.
    unsafe { GetSystemMetrics(SM_SWAPBUTTON) != 0 }
}

/// See [`SWITCH`], here `to`.
fn switched_on(to: Option<&OsStr>) -> bool {
    to.is_some_and(|v| v == "on" || v == "unraised")
}

/// See [`SWITCH`].
pub fn unraised_only() -> bool {
    std::env::var_os(SWITCH).is_some_and(|v| v == "unraised")
}

fn is_down(button: u8) -> bool {
    let vk = BUTTONS[usize::from(button)].0;
    // SAFETY: a plain call; the high bit is "down now".
    unsafe { GetAsyncKeyState(vk.into()) < 0 }
}

type Object = *mut c_void;

/// What every interface starts with: `IUnknown`, then `IInspectable`.
#[repr(C)]
struct Base {
    query_interface: unsafe extern "system" fn(Object, *const GUID, *mut Object) -> HRESULT,
    add_ref: unsafe extern "system" fn(Object) -> u32,
    release: unsafe extern "system" fn(Object) -> u32,
    get_iids: unsafe extern "system" fn(Object, *mut u32, *mut *mut GUID) -> HRESULT,
    get_runtime_class_name: unsafe extern "system" fn(Object, *mut Object) -> HRESULT,
    get_trust_level: unsafe extern "system" fn(Object, *mut i32) -> HRESULT,
}

/// `IActivationFactory`.
#[repr(C)]
struct Factory {
    base: Base,
    activate_instance: unsafe extern "system" fn(Object, *mut Object) -> HRESULT,
}

#[repr(C)]
struct InjectorStatics {
    base: Base,
    try_create: unsafe extern "system" fn(Object, *mut Object) -> HRESULT,
}

/// The start of `IInputInjector`.
#[repr(C)]
struct Injector {
    base: Base,
    inject_keyboard_input: usize,
    inject_mouse_input: unsafe extern "system" fn(Object, Object) -> HRESULT,
}

/// The start of `IInjectedInputMouseInfo`.
#[repr(C)]
struct MouseInfo {
    base: Base,
    mouse_options: usize,
    set_mouse_options: unsafe extern "system" fn(Object, u32) -> HRESULT,
    mouse_data: usize,
    set_mouse_data: unsafe extern "system" fn(Object, u32) -> HRESULT,
}

/// `IIterable<InjectedInputMouseInfo>`.
#[repr(C)]
struct Iterable {
    base: Base,
    first: unsafe extern "system" fn(Object, *mut Object) -> HRESULT,
}

/// `IIterator<InjectedInputMouseInfo>`.
#[repr(C)]
struct Walk {
    base: Base,
    current: unsafe extern "system" fn(Object, *mut Object) -> HRESULT,
    has_current: unsafe extern "system" fn(Object, *mut u8) -> HRESULT,
    move_next: unsafe extern "system" fn(Object, *mut u8) -> HRESULT,
    get_many: unsafe extern "system" fn(Object, u32, *mut Object, *mut u32) -> HRESULT,
}

const IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IINSPECTABLE: GUID = GUID::from_u128(0xaf86e2e0_b12d_4c6a_9c5a_d7aa65101e90);
/// Any thread may call it as it is.
const IAGILE: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);
const IFACTORY: GUID = GUID::from_u128(0x00000035_0000_0000_c000_000000000046);
const IINJECTOR_STATICS: GUID = GUID::from_u128(0xdeae6943_7402_4141_a5c6_0c01aa57b16a);
const IMOUSE_INFO: GUID = GUID::from_u128(0x96f56e6b_e47a_5cf4_418d_8a5fb9670c7d);
/// Made from the names of the two types, as for every generic interface.
const IITERABLE: GUID = GUID::from_u128(0x6c34e5bd_0fa4_5244_89fb_04bfd480ecd8);
const IITERATOR: GUID = GUID::from_u128(0x9604d1d9_1744_5bd3_b5b9_d47b9434facb);

const INJECTOR_CLASS: &str = "Windows.UI.Input.Preview.Injection.InputInjector";
const MOUSE_INFO_CLASS: &str = "Windows.UI.Input.Preview.Injection.InjectedInputMouseInfo";

const S_OK: HRESULT = 0;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_BOUNDS: HRESULT = 0x8000_000B_u32 as i32;

/// A reference to an object of the Windows Runtime.
struct Com(NonNull<c_void>);

impl Com {
    /// Takes over the reference a call that returned `hr` left in `object`.
    ///
    /// # Safety
    ///
    /// `object` is null or a reference no one else lets go of.
    unsafe fn from_call(what: &str, hr: HRESULT, object: Object) -> Result<Com, String> {
        match NonNull::new(object) {
            Some(o) if hr >= 0 => Ok(Com(o)),
            _ => Err(format!("{what}: {hr:#010x}")),
        }
    }

    /// The object's functions.
    ///
    /// # Safety
    ///
    /// The object is of the interface that `V` starts.
    unsafe fn table<V>(&self) -> &V {
        // SAFETY: an object starts with the pointer to them, and they stay
        // while there is a reference to it.
        unsafe { &**self.0.as_ptr().cast::<*const V>() }
    }

    fn as_ptr(&self) -> Object {
        self.0.as_ptr()
    }
}

impl Clone for Com {
    fn clone(&self) -> Com {
        // SAFETY: every interface starts with `Base`.
        unsafe { (self.table::<Base>().add_ref)(self.as_ptr()) };
        Com(self.0)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: as above; the reference is this one's.
        unsafe { (self.table::<Base>().release)(self.as_ptr()) };
    }
}

/// `name`, ending in 0.
fn wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(Some(0)).collect()
}

/// The library `name` of System32, and of no other folder. It stays loaded.
fn system_library(name: &str) -> Result<HMODULE, String> {
    // SAFETY: the name ends in 0.
    let dll = unsafe {
        LoadLibraryExW(
            wide(name).as_ptr(),
            null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if dll.is_null() {
        return Err(format!("{name}: {}", std::io::Error::last_os_error()));
    }
    Ok(dll)
}

/// The function `$name` of `$dll`, as the type wanted.
macro_rules! function {
    ($dll:expr, $name:literal) => {
        // SAFETY: the name ends in 0; the types wanted are those the
        // functions are documented with.
        match unsafe { GetProcAddress($dll, concat!($name, "\0").as_ptr()) } {
            Some(f) => unsafe { std::mem::transmute(f) },
            None => return Err(concat!("no ", $name).into()),
        }
    };
}

/// The file name of the library that has `class`, as the PC's administrators
/// have it registered.
fn library_of(class: &str) -> Result<String, String> {
    let key = wide(&format!(
        r"SOFTWARE\Microsoft\WindowsRuntime\ActivatableClassId\{class}"
    ));
    let mut path = [0u16; 512];
    let mut bytes = size_of_val(&path) as u32;
    // SAFETY: both names end in 0; the buffer is as long as said.
    let e = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            wide("DllPath").as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            path.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if e != 0 {
        let e = std::io::Error::from_raw_os_error(e as i32);
        return Err(format!("no library registered for {class}: {e}"));
    }
    let end = path.iter().position(|c| *c == 0).unwrap_or(path.len());
    file_name(&String::from_utf16_lossy(&path[..end]))
        .ok_or_else(|| format!("no library named for {class}"))
}

/// The last part of `path`, which names no folder nor drive.
fn file_name(path: &str) -> Option<String> {
    let name = path.rsplit(['\\', '/']).next()?;
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let dll = name.to_ascii_lowercase().ends_with(".dll");
    (dll && name.chars().all(plain)).then(|| name.into())
}

type GetFactory = unsafe extern "system" fn(Object, *mut Object) -> HRESULT;

/// The functions of `combase.dll` it takes. Not linked with: a Windows
/// without one of them would not start Floe.
struct Runtime {
    increment_mta_usage: unsafe extern "system" fn(*mut Object) -> HRESULT,
    create_string: unsafe extern "system" fn(*const u16, u32, *mut Object) -> HRESULT,
    delete_string: unsafe extern "system" fn(Object) -> HRESULT,
    get_activation_factory: unsafe extern "system" fn(Object, *const GUID, *mut Object) -> HRESULT,
    /// This is the input helper: see the module documentation.
    system: bool,
}

impl Runtime {
    fn load(system: bool) -> Result<Runtime, String> {
        let dll = system_library("combase.dll")?;
        Ok(Runtime {
            increment_mta_usage: function!(dll, "CoIncrementMTAUsage"),
            create_string: function!(dll, "WindowsCreateString"),
            delete_string: function!(dll, "WindowsDeleteString"),
            get_activation_factory: function!(dll, "RoGetActivationFactory"),
            system,
        })
    }

    /// Calls `f` with `name` as the runtime has its strings.
    fn with_name<T>(&self, name: &str, f: impl FnOnce(Object) -> T) -> Result<T, String> {
        let wide: Vec<u16> = name.encode_utf16().collect();
        let mut string = null_mut();
        // SAFETY: the characters are copied, as many as there are.
        let hr = unsafe { (self.create_string)(wide.as_ptr(), wide.len() as u32, &mut string) };
        if hr < 0 {
            return Err(format!("WindowsCreateString: {hr:#010x}"));
        }
        let r = f(string);
        // SAFETY: made above, and used no more.
        unsafe { (self.delete_string)(string) };
        Ok(r)
    }

    /// What makes the objects of `class`, by its interface `iid`.
    fn factory(&self, class: &str, iid: &GUID) -> Result<Com, String> {
        let mut factory = null_mut();
        if !self.system {
            let hr = self.with_name(class, |name| {
                // SAFETY: the reference is written into a local.
                unsafe { (self.get_activation_factory)(name, iid, &mut factory) }
            })?;
            // SAFETY: `factory` is what the call left there.
            return unsafe { Com::from_call(class, hr, factory) };
        }
        let library = library_of(class)?;
        let get: GetFactory = function!(system_library(&library)?, "DllGetActivationFactory");
        let hr = self.with_name(class, |name| {
            // SAFETY: as above.
            unsafe { get(name, &mut factory) }
        })?;
        // SAFETY: as above, and what it is asked for goes into a local.
        unsafe {
            let any = Com::from_call(&format!("{class} of {library}"), hr, factory)?;
            let mut factory = null_mut();
            let hr = (any.table::<Base>().query_interface)(any.as_ptr(), iid, &mut factory);
            Com::from_call(class, hr, factory)
        }
    }

    fn injector(&self) -> Result<Com, String> {
        let factory = self.factory(INJECTOR_CLASS, &IINJECTOR_STATICS)?;
        let mut injector = null_mut();
        // SAFETY: of the interface asked for; the reference is what the call
        // left there.
        unsafe {
            let f = factory.table::<InjectorStatics>().try_create;
            let hr = f(factory.as_ptr(), &mut injector);
            Com::from_call("InputInjector.TryCreate", hr, injector)
        }
    }

    fn mouse_info(&self, options: u32, data: u32) -> Result<Com, String> {
        let factory = self.factory(MOUSE_INFO_CLASS, &IFACTORY)?;
        let mut object = null_mut();
        // SAFETY: each reference is what the call before left there; the
        // functions are of the interface asked for.
        unsafe {
            let f = factory.table::<Factory>().activate_instance;
            let hr = f(factory.as_ptr(), &mut object);
            let object = Com::from_call("no InjectedInputMouseInfo", hr, object)?;
            let mut info = null_mut();
            let hr =
                (object.table::<Base>().query_interface)(object.as_ptr(), &IMOUSE_INFO, &mut info);
            let info = Com::from_call("no IInjectedInputMouseInfo", hr, info)?;
            let t = info.table::<MouseInfo>();
            for hr in [
                (t.set_mouse_options)(info.as_ptr(), options),
                (t.set_mouse_data)(info.as_ptr(), data),
            ] {
                if hr < 0 {
                    return Err(format!("InjectedInputMouseInfo: {hr:#010x}"));
                }
            }
            Ok(info)
        }
    }
}

/// The `InputInjector` with a list of one for each button, up and down.
pub struct InputInjector {
    injector: Com,
    buttons: Vec<[Com; 2]>,
}

// SAFETY: made in the multithreaded apartment, which stays. The threads that
// inject are in it, too, as every one is that asked for no other, and those of
// it may call its objects as they are.
unsafe impl Send for InputInjector {}

impl InputInjector {
    /// `None` unless it is switched on (see [`SWITCH`]) or, logged, where
    /// there is none. With `system`, for the input helper.
    pub fn new(system: bool) -> Option<InputInjector> {
        if !switched_on(std::env::var_os(SWITCH).as_deref()) {
            return None;
        }
        let made = within(MADE_WITHIN, move || {
            // Where a thread starts out; the helper's others may be on
            // another desktop.
            let desktop = crate::windesk::thread_desktop();
            if !desktop.is_some_and(|d| d.eq_ignore_ascii_case(crate::turn::USER_DESKTOP)) {
                return Err("not on the user's desktop".into());
            }
            InputInjector::make(system)
        });
        match made {
            Ok(i) => {
                crate::win::log("a press after a move goes in with InputInjector");
                Some(i)
            }
            Err(e) => {
                crate::win::log(format!("every press goes in with SendInput: {e}"));
                None
            }
        }
    }

    fn make(system: bool) -> Result<InputInjector, String> {
        let runtime = Runtime::load(system)?;
        let mut kept = null_mut();
        // SAFETY: the cookie, written into a local, is not given back: the
        // process has a multithreaded apartment from now on.
        let hr = unsafe { (runtime.increment_mta_usage)(&mut kept) };
        if hr < 0 {
            return Err(format!("CoIncrementMTAUsage: {hr:#010x}"));
        }
        let injector = runtime.injector()?;
        let buttons = BUTTONS
            .iter()
            .map(|&(_, press, release, data)| {
                Ok([
                    list_of(runtime.mouse_info(release, data)?),
                    list_of(runtime.mouse_info(press, data)?),
                ])
            })
            .collect::<Result<_, String>>()?;
        Ok(InputInjector { injector, buttons })
    }

    fn call(&mut self, button: u8, down: bool) -> HRESULT {
        let list = &self.buttons[usize::from(button)][usize::from(down)];
        // SAFETY: `IInputInjector`'s, with a list of the type it takes.
        unsafe {
            let f = self.injector.table::<Injector>().inject_mouse_input;
            f(self.injector.as_ptr(), list.as_ptr())
        }
    }

    /// Puts `button` in and waits until it is, for [`COMES_WITHIN`] at most
    /// and, with `blind`, for all of it (see [`crate::press::Ways::inject`]).
    ///
    /// The same button of the PC's own mouse, used meanwhile, is taken for
    /// it: at worst the one input after it goes in ahead of it.
    pub fn put(&mut self, button: u8, down: bool, blind: bool) -> Went {
        let what = if down { "press" } else { "release" };
        let hr = self.call(button, down);
        if hr < 0 {
            crate::win::log(format!(
                "InputInjector failed ({hr:#010x}): the {what} of button {button} goes in with \
                 SendInput"
            ));
            return Went::Refused;
        }
        if seen(COMES_WITHIN, || !blind && is_down(button) == down) {
            return Went::In;
        }
        crate::win::log(format!(
            "InputInjector: the {what} of button {button} was not seen to go in within {} ms \
             (late, lost, or taken by another program)",
            COMES_WITHIN.as_millis()
        ));
        Went::Unseen
    }
}

/// Whether `is_so` within `time` from now. It is looked at once more after
/// that: the thread may have been kept off the processor meanwhile.
fn seen(time: Duration, is_so: impl Fn() -> bool) -> bool {
    let started = Instant::now();
    loop {
        let waited = started.elapsed();
        if is_so() {
            return true;
        }
        if waited >= time {
            return false;
        }
        thread::sleep(if waited < SOON { LOOK } else { LOOK_LATER });
    }
}

/// What `make` makes, on a thread of its own, if it does `within` that long.
fn within<T: Send + 'static>(
    within: Duration,
    make: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (ready, made) = mpsc::channel();
    thread::Builder::new()
        .name("injector".into())
        .spawn(move || ready.send(make()))
        .map_err(|e| e.to_string())?;
    match made.recv_timeout(within) {
        Ok(made) => made,
        Err(RecvTimeoutError::Timeout) => Err(format!("not made within {within:?}")),
        Err(RecvTimeoutError::Disconnected) => Err("it panicked".into()),
    }
}

/// A list of one, `item`, and with the other table the way through it.
#[repr(C)]
struct One<V: 'static> {
    table: &'static V,
    refs: AtomicU32,
    item: Com,
    /// Gone past, on the way through.
    past: AtomicBool,
}

static ITERABLE: Iterable = Iterable {
    base: base::<Iterable>(),
    first,
};

static ITERATOR: Walk = Walk {
    base: base::<Walk>(),
    current,
    has_current,
    move_next,
    get_many,
};

/// The interface whose functions these are.
trait Is: 'static {
    const IID: GUID;
}

impl Is for Iterable {
    const IID: GUID = IITERABLE;
}

impl Is for Walk {
    const IID: GUID = IITERATOR;
}

fn list_of(item: Com) -> Com {
    one(&ITERABLE, item)
}

fn one<V: Is>(table: &'static V, item: Com) -> Com {
    let object = Box::new(One {
        table,
        refs: AtomicU32::new(1),
        item,
        past: AtomicBool::new(false),
    });
    Com(NonNull::from(Box::leak(object)).cast())
}

const fn base<V: Is>() -> Base {
    Base {
        query_interface: query_interface::<V>,
        add_ref: add_ref::<V>,
        release: release::<V>,
        get_iids,
        get_runtime_class_name,
        get_trust_level,
    }
}

// SAFETY of all below: the system calls them with an object made by `one`
// with the table they are in, while it holds a reference, and with pointers
// it may be given null for but that are its own to write to otherwise.

unsafe fn this<'a, V: Is>(object: Object) -> &'a One<V> {
    unsafe { &*object.cast::<One<V>>() }
}

/// Writes `value` to `out`, if there is one.
unsafe fn give<T>(out: *mut T, value: impl FnOnce() -> T) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { out.write(value()) };
    S_OK
}

/// A reference for the caller to let go of.
fn given(c: Com) -> Object {
    std::mem::ManuallyDrop::new(c).as_ptr()
}

fn same(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

unsafe extern "system" fn query_interface<V: Is>(
    object: Object,
    iid: *const GUID,
    out: *mut Object,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    let known = [IUNKNOWN, IINSPECTABLE, IAGILE, V::IID];
    unsafe {
        if known.iter().any(|k| same(k, &*iid)) {
            add_ref::<V>(object);
            out.write(object);
            S_OK
        } else {
            out.write(null_mut());
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn add_ref<V: Is>(object: Object) -> u32 {
    unsafe { this::<V>(object) }
        .refs
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn release<V: Is>(object: Object) -> u32 {
    let left = unsafe { this::<V>(object) }
        .refs
        .fetch_sub(1, Ordering::AcqRel)
        - 1;
    if left == 0 {
        drop(unsafe { Box::from_raw(object.cast::<One<V>>()) });
    }
    left
}

unsafe extern "system" fn get_iids(_: Object, n: *mut u32, iids: *mut *mut GUID) -> HRESULT {
    unsafe {
        match give(iids, null_mut) {
            S_OK => give(n, || 0),
            hr => hr,
        }
    }
}

unsafe extern "system" fn get_runtime_class_name(_: Object, name: *mut Object) -> HRESULT {
    unsafe { give(name, null_mut) }
}

unsafe extern "system" fn get_trust_level(_: Object, level: *mut i32) -> HRESULT {
    unsafe { give(level, || 0) }
}

unsafe extern "system" fn first(object: Object, out: *mut Object) -> HRESULT {
    unsafe {
        let item = &this::<Iterable>(object).item;
        give(out, || given(one(&ITERATOR, item.clone())))
    }
}

unsafe extern "system" fn current(object: Object, out: *mut Object) -> HRESULT {
    unsafe {
        let it = this::<Walk>(object);
        if it.past.load(Ordering::Acquire) {
            return match give(out, null_mut) {
                S_OK => E_BOUNDS,
                hr => hr,
            };
        }
        give(out, || given(it.item.clone()))
    }
}

unsafe extern "system" fn has_current(object: Object, out: *mut u8) -> HRESULT {
    unsafe {
        let it = this::<Walk>(object);
        give(out, || u8::from(!it.past.load(Ordering::Acquire)))
    }
}

unsafe extern "system" fn move_next(object: Object, out: *mut u8) -> HRESULT {
    unsafe {
        this::<Walk>(object).past.store(true, Ordering::Release);
        give(out, || 0)
    }
}

unsafe extern "system" fn get_many(
    object: Object,
    room: u32,
    items: *mut Object,
    n: *mut u32,
) -> HRESULT {
    unsafe {
        let it = this::<Walk>(object);
        if n.is_null() || (room > 0 && items.is_null()) {
            return E_POINTER;
        }
        let one = room > 0 && !it.past.swap(true, Ordering::AcqRel);
        if one {
            items.write(given(it.item.clone()));
        }
        n.write(one.into());
    }
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The number of references to `c`, one of [`one`]'s.
    fn refs<V: Is>(c: &Com) -> u32 {
        unsafe { this::<V>(c.as_ptr()) }
            .refs
            .load(Ordering::Acquire)
    }

    #[test]
    fn a_list_gives_its_item_once_and_lets_go_of_it() {
        // Any object will do for the item.
        let item = list_of(one(&ITERATOR, one_alone()));
        let list = list_of(item.clone());
        assert_eq!(refs::<Iterable>(&item), 2);
        unsafe {
            for iid in [IUNKNOWN, IINSPECTABLE, IAGILE, IITERABLE] {
                let mut o = null_mut();
                let hr = (list.table::<Base>().query_interface)(list.as_ptr(), &iid, &mut o);
                let o = Com::from_call("", hr, o).unwrap();
                assert_eq!((o.0, refs::<Iterable>(&o)), (list.0, 2));
            }
            let mut o = list.as_ptr();
            let f = list.table::<Base>().query_interface;
            assert_eq!(f(list.as_ptr(), &IITERATOR, &mut o), E_NOINTERFACE);
            assert!(o.is_null());

            let walk = || {
                let mut it = null_mut();
                let hr = (list.table::<Iterable>().first)(list.as_ptr(), &mut it);
                Com::from_call("", hr, it).unwrap()
            };
            let it = walk();
            let t = it.table::<Walk>();
            let (mut has, mut o) = (9, null_mut());
            assert_eq!((t.has_current)(it.as_ptr(), &mut has), S_OK);
            assert_eq!(has, 1);
            let hr = (t.current)(it.as_ptr(), &mut o);
            assert_eq!(Com::from_call("", hr, o).unwrap().0, item.0);
            assert_eq!((t.move_next)(it.as_ptr(), &mut has), S_OK);
            assert_eq!(has, 0);
            assert_eq!((t.has_current)(it.as_ptr(), &mut has), S_OK);
            assert_eq!(has, 0);
            assert_eq!((t.current)(it.as_ptr(), &mut o), E_BOUNDS);
            assert!(o.is_null());

            let all = walk();
            let t = all.table::<Walk>();
            let (mut items, mut n) = ([null_mut(); 3], 9);
            for want in [1, 0] {
                let hr = (t.get_many)(all.as_ptr(), 3, items.as_mut_ptr(), &mut n);
                assert_eq!((hr, n), (S_OK, want));
            }
            assert_eq!(Com::from_call("", S_OK, items[0]).unwrap().0, item.0);
        }
        drop(list);
        assert_eq!(refs::<Iterable>(&item), 1);
    }

    /// An object with nothing in it but itself to let go of.
    fn one_alone() -> Com {
        unsafe extern "system" fn count(_: Object) -> u32 {
            1
        }
        static ALONE: Base = Base {
            add_ref: count,
            release: count,
            ..base::<Iterable>()
        };
        static TABLE: &Base = &ALONE;
        Com(NonNull::from(&TABLE).cast())
    }

    #[test]
    fn it_is_off_unless_switched_on() {
        for to in [None, Some(""), Some("off"), Some("1")] {
            assert!(!switched_on(to.map(OsStr::new)), "{to:?}");
        }
        for to in ["on", "unraised"] {
            assert!(switched_on(Some(OsStr::new(to))), "{to}");
        }
    }

    /// Whatever this Windows has: made, or said why not.
    #[test]
    fn an_injector_is_made_or_the_reason_is_told() {
        for system in [false, true] {
            match InputInjector::make(system) {
                Ok(i) => assert_eq!(i.buttons.len(), BUTTONS.len()),
                Err(e) => assert!(!e.is_empty()),
            }
        }
    }

    #[test]
    fn a_library_is_named_without_its_folder() {
        for path in [
            r"C:\Windows\System32\a-b.c_1.dll",
            "a-b.c_1.dll",
            "x:/y/a-b.c_1.dll",
        ] {
            assert_eq!(file_name(path).as_deref(), Some("a-b.c_1.dll"));
        }
        for path in [
            "",
            "a.exe",
            r"C:\a.dll\",
            "c:a.dll",
            r"C:\a b.dll",
            "a.dll:b.dll",
        ] {
            assert_eq!(file_name(path), None, "{path}");
        }
    }

    #[test]
    fn it_is_made_in_time_or_the_reason_is_told() {
        let long = Duration::from_secs(5);
        assert_eq!(within(long, || Ok(7)), Ok(7));
        assert_eq!(within::<()>(long, || Err("why".into())), Err("why".into()));
        assert!(within::<()>(long, || panic!("on purpose")).is_err());
        let late = || {
            thread::sleep(Duration::from_millis(300));
            Ok(())
        };
        assert!(within(Duration::from_millis(10), late).is_err());
    }

    #[test]
    fn what_came_while_the_thread_was_kept_off_the_processor_is_seen() {
        let (ms, looks) = (Duration::from_millis, std::cell::Cell::new(0));
        let look = |from: u32, takes: Duration| {
            looks.set(looks.get() + 1);
            thread::sleep(takes);
            looks.get() >= from
        };
        assert!(seen(ms(20), || look(2, ms(60))));
        looks.set(0);
        assert!(seen(ms(0), || look(1, ms(0))));
        looks.set(0);
        assert!(!seen(ms(20), || look(u32::MAX, ms(1))));
        assert!(looks.get() > 2);
    }
}
