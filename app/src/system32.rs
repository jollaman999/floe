//! Has Windows take the DLLs this program is linked with from its own
//! folder, System32, alone. Otherwise most of them (dxgi, opengl32, winmm,
//! dwmapi) are looked for beside the program first, and a file of that name
//! in the downloads folder would run as Floe, with its rights: also with an
//! administrator's, once approved.
//!
//! What says so is the `DependentLoadFlags` of the program's load
//! configuration, which Windows 10 1607 and later read before any of them is
//! loaded. lld, which links the ARM64 release, takes the configuration by its
//! name. GNU ld leaves it out of the program's header, so
//! `scripts/release/system32.py` puts it there in a release; a program built
//! with GNU ld any other way goes without. MSVC's linker has an option for it
//! (`build.rs`).

/// `IMAGE_LOAD_CONFIG_DIRECTORY64`, of which only the size and the flags
/// are given.
#[repr(C, align(8))]
pub struct LoadConfig {
    size: u32,
    before: [u8; 74],
    dependent_load_flags: u16,
    after: [u8; 240],
}

const _: () = assert!(size_of::<LoadConfig>() == 320);
const _: () = assert!(std::mem::offset_of!(LoadConfig, dependent_load_flags) == 78);

/// The name the linkers know it by.
#[unsafe(no_mangle)]
#[used]
pub static _load_config_used: LoadConfig = LoadConfig {
    size: size_of::<LoadConfig>() as u32,
    before: [0; 74],
    dependent_load_flags: windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32
        as u16,
    after: [0; 240],
};
