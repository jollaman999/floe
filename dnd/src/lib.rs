//! Dragging files from one screen onto another: the parts the server and the
//! client share.
//!
//! A [`source::DragSource`] (one per OS) learns which files the user drags
//! toward another screen. A [`sink::DragSink`] (one per OS) starts a native
//! drag of files that come from another screen; [`stream`] (from
//! `clip::files`) lets it drop a large copy before the files are in. A copy
//! on the clipboard is shown as files while it comes by `stream_linux`
//! (FUSE) and `stream_nfs` (macOS, a local NFS server).

use std::fmt;
use std::str::FromStr;

mod cpu;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod own_mac;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod promise_mac;
pub mod sink;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod sink_mac;
#[cfg(target_os = "linux")]
pub mod sink_wayland;
#[cfg_attr(not(windows), allow(dead_code))]
mod sink_win;
#[cfg(target_os = "linux")]
pub mod sink_x11;
pub mod source;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod source_mac;
#[cfg(target_os = "linux")]
pub mod source_wayland;
#[cfg_attr(not(windows), allow(dead_code))]
mod source_win;
#[cfg(target_os = "linux")]
pub mod source_x11;
pub use clip::files::stream;
#[cfg(target_os = "linux")]
pub mod stream_fs;
#[cfg(target_os = "linux")]
pub mod stream_linux;
#[cfg(any(target_os = "macos", all(unix, test)))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod stream_nfs;

#[cfg(windows)]
pub use sink_win::{GRIP_CLASS, WinSink};
#[cfg(windows)]
pub use source_win::WinSource;

/// Where a log line goes: each program has its own prefix.
pub type Log = fn(fmt::Arguments<'_>);

/// Where the client screen sits relative to the server screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

impl FromStr for Side {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "left" => Ok(Side::Left),
            "right" => Ok(Side::Right),
            "top" => Ok(Side::Top),
            "bottom" => Ok(Side::Bottom),
            _ => Err(format!(
                "unknown side {s:?}, expected left/right/top/bottom"
            )),
        }
    }
}

impl Side {
    /// The side across: left for right, top for bottom.
    pub fn opposite(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
            Side::Top => Side::Bottom,
            Side::Bottom => Side::Top,
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Side::Left => "left",
            Side::Right => "right",
            Side::Top => "top",
            Side::Bottom => "bottom",
        })
    }
}

/// Screen rectangle in pixels; `right` and `bottom` are exclusive (like Win32 `RECT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }

    /// The pixel inside the rectangle closest to (x, y).
    pub fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        (
            x.clamp(self.left, (self.right - 1).max(self.left)),
            y.clamp(self.top, (self.bottom - 1).max(self.top)),
        )
    }
}

/// The processor time the calling thread took so far: unlike the time that
/// passed, not longer while other programs keep the processors busy.
#[cfg(all(test, unix))]
fn thread_time() -> std::time::Duration {
    use std::ffi::{c_int, c_long};
    #[repr(C)]
    struct Timespec {
        sec: c_long,
        nsec: c_long,
    }
    unsafe extern "C" {
        fn clock_gettime(clock: c_int, t: *mut Timespec) -> c_int;
    }
    #[cfg(target_os = "macos")]
    const CLOCK_THREAD_CPUTIME_ID: c_int = 16;
    #[cfg(not(target_os = "macos"))]
    const CLOCK_THREAD_CPUTIME_ID: c_int = 3;
    let mut t = Timespec { sec: 0, nsec: 0 };
    // SAFETY: `t` is writable for the call.
    assert_eq!(unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut t) }, 0);
    std::time::Duration::new(t.sec as u64, t.nsec as u32)
}
