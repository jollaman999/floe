//! What others press on this computer while nobody has what an ended input
//! helper left down: this computer's own devices and other programs. What
//! they press now is theirs, and stays down (see `winmap::Left`).
//!
//! Only while there is something left (a helper was ended as it held it):
//! raw input of the mouse and the keyboard comes to a thread of its own
//! then, and ends with it. Each press is looked at only for whether it is
//! one of those left down, and nothing else of it is kept or logged.

use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse as km;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG, PM_REMOVE,
    PeekMessageW, PostThreadMessageW, WM_APP, WM_INPUT, WM_QUIT,
};

use crate::win::last_input;
use crate::winmap::{Left, Pressed, lock};

/// To the thread: take all input that came, and say so.
const WM_CATCH_UP: u32 = WM_APP + 1;
/// How long that is waited for.
const CATCH_UP: Duration = Duration::from_millis(100);
/// How long the thread is given to start.
const START: Duration = Duration::from_secs(1);

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Looks at what others press until it is dropped.
pub(crate) struct Others {
    id: u32,
    caught_up: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Others {
    /// `None` (logged) when they cannot be looked at.
    pub(crate) fn watch(left: Arc<Mutex<Left>>) -> Option<Others> {
        let (ready, started) = mpsc::channel();
        let (up, caught_up) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("others".into())
            .spawn(move || run(&left, &ready, &up))
            .ok()?;
        let id = started.recv_timeout(START).ok().flatten()?;
        Some(Others {
            id,
            caught_up,
            thread: Some(thread),
        })
    }

    /// Returns once all that came before was looked at.
    pub(crate) fn catch_up(&self) {
        while self.caught_up.try_recv().is_ok() {}
        // SAFETY: a plain call; the thread made its message queue.
        if unsafe { PostThreadMessageW(self.id, WM_CATCH_UP, 0, 0) } != 0 {
            let _ = self.caught_up.recv_timeout(CATCH_UP);
        }
    }
}

impl Drop for Others {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { PostThreadMessageW(self.id, WM_QUIT, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The thread: sends its id once input comes to it (`None` when it does
/// not), and takes it until `WM_QUIT`.
fn run(left: &Mutex<Left>, ready: &Sender<Option<u32>>, up: &Sender<()>) {
    let Some(hwnd) = sink() else {
        log(format!(
            "cannot look at what is pressed at this computer: {}",
            std::io::Error::last_os_error()
        ));
        let _ = ready.send(None);
        return;
    };
    let from = last_input();
    let whole = lock(left).watched(from);
    log(if whole {
        "the helper before this one left something down: looking at whether it is pressed here"
    } else {
        "the helper before this one left something down, and there was input here before this one \
         could look at it: leaving that down"
    });
    // SAFETY: plain calls; the window made this thread's message queue.
    let _ = ready.send(Some(unsafe { GetCurrentThreadId() }));
    unsafe {
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            match msg.message {
                WM_INPUT => take(left, &msg),
                WM_CATCH_UP if msg.hwnd.is_null() => {
                    while PeekMessageW(&mut msg, null_mut(), WM_INPUT, WM_INPUT, PM_REMOVE) != 0 {
                        take(left, &msg);
                    }
                    let _ = up.send(());
                }
                _ => {
                    DispatchMessageW(&msg);
                }
            }
        }
        while PeekMessageW(&mut msg, null_mut(), WM_INPUT, WM_INPUT, PM_REMOVE) != 0 {
            take(left, &msg);
        }
        // Its input ends with it.
        DestroyWindow(hwnd);
    }
}

/// A window on the desktop that gets the input, which the raw input of every
/// mouse and keyboard goes to, whatever is in front.
fn sink() -> Option<HWND> {
    if !crate::windesk::to_input_desktop() {
        return None;
    }
    let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
    // SAFETY: the strings and the devices outlive the calls.
    unsafe {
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
            null_mut(),
            null(),
        );
        if hwnd.is_null() {
            return None;
        }
        // The generic desktop's mouse and keyboard.
        let devices = [2, 6].map(|usage| RAWINPUTDEVICE {
            usUsagePage: 1,
            usUsage: usage,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        });
        if RegisterRawInputDevices(
            devices.as_ptr(),
            devices.len() as u32,
            size_of::<RAWINPUTDEVICE>() as u32,
        ) == 0
        {
            DestroyWindow(hwnd);
            return None;
        }
        Some(hwnd)
    }
}

/// One input that came.
fn take(left: &Mutex<Left>, msg: &MSG) {
    // SAFETY: the buffer is as long as said, and the part read is the one the
    // header names; an input of another kind is not read.
    let input = unsafe {
        let mut raw: RAWINPUT = zeroed();
        let mut len = size_of::<RAWINPUT>() as u32;
        let got = GetRawInputData(
            msg.lParam as HRAWINPUT,
            RID_INPUT,
            (&raw mut raw).cast(),
            &mut len,
            size_of::<RAWINPUTHEADER>() as u32,
        );
        match (got, raw.header.dwType) {
            (0 | u32::MAX, _) => None,
            (_, RIM_TYPEMOUSE) => {
                let flags = raw.data.mouse.Anonymous.Anonymous.usButtonFlags;
                Some(Pressed::buttons(flags))
            }
            (_, RIM_TYPEKEYBOARD) => {
                let k = raw.data.keyboard;
                Some(Pressed::key(k.VKey, k.MakeCode, k.Flags))
            }
            _ => None,
        }
    };
    let mut left = lock(left);
    match input {
        // SAFETY: a plain call.
        Some(pressed) => left.input(msg.time, &pressed, |scan| unsafe {
            km::MapVirtualKeyW(scan.into(), km::MAPVK_VSC_TO_VK_EX) as u16
        }),
        None => left.missed(),
    }
}
