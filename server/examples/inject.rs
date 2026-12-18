//! Injects synthetic input with `SendInput`, for testing the server without a person.
//!
//! Usage: inject STEP...
//!   abs X Y            move the cursor to (X, Y) in physical desktop pixels
//!   rel DX DY N MS     N relative moves of (DX, DY), MS milliseconds apart
//!   key VK             press and release virtual key VK (decimal or 0x hex)
//!   click              left button down and up
//!   wheel N            N wheel notches (positive = up)
//!   sleep MS           wait
//!   pos                print the cursor position

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    imp::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("inject only runs on Windows");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
mod imp {
    use std::mem::size_of;
    use std::process::ExitCode;
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
        MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    fn send(inputs: &[INPUT]) -> bool {
        let n = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            )
        };
        if n as usize != inputs.len() {
            eprintln!("SendInput failed: {}", std::io::Error::last_os_error());
            return false;
        }
        true
    }

    fn mouse(dx: i32, dy: i32, data: i32, flags: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn key(vk: u16, up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn normalize(v: i32, origin: i32, len: i32) -> i32 {
        ((i64::from(v - origin) * 65_535) / i64::from((len - 1).max(1))) as i32
    }

    fn pos() -> (i32, i32) {
        let mut p = POINT { x: 0, y: 0 };
        unsafe { GetCursorPos(&mut p) };
        (p.x, p.y)
    }

    fn num(s: Option<String>) -> Option<i32> {
        let s = s?;
        match s.strip_prefix("0x") {
            Some(hex) => i32::from_str_radix(hex, 16).ok(),
            None => s.parse().ok(),
        }
    }

    pub fn main() -> ExitCode {
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let mut args = std::env::args().skip(1);
        while let Some(step) = args.next() {
            let ok = match step.as_str() {
                "abs" => match (num(args.next()), num(args.next())) {
                    (Some(x), Some(y)) => {
                        let (vx, vy, vw, vh) = unsafe {
                            (
                                GetSystemMetrics(SM_XVIRTUALSCREEN),
                                GetSystemMetrics(SM_YVIRTUALSCREEN),
                                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                                GetSystemMetrics(SM_CYVIRTUALSCREEN),
                            )
                        };
                        send(&[mouse(
                            normalize(x, vx, vw),
                            normalize(y, vy, vh),
                            0,
                            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        )])
                    }
                    _ => false,
                },
                "rel" => match (
                    num(args.next()),
                    num(args.next()),
                    num(args.next()),
                    num(args.next()),
                ) {
                    (Some(dx), Some(dy), Some(n), Some(ms)) => (0..n).all(|_| {
                        let ok = send(&[mouse(dx, dy, 0, MOUSEEVENTF_MOVE)]);
                        thread::sleep(Duration::from_millis(ms as u64));
                        ok
                    }),
                    _ => false,
                },
                "key" => match num(args.next()) {
                    Some(vk) => send(&[key(vk as u16, false), key(vk as u16, true)]),
                    None => false,
                },
                "click" => send(&[
                    mouse(0, 0, 0, MOUSEEVENTF_LEFTDOWN),
                    mouse(0, 0, 0, MOUSEEVENTF_LEFTUP),
                ]),
                "wheel" => match num(args.next()) {
                    Some(n) => send(&[mouse(0, 0, n * 120, MOUSEEVENTF_WHEEL)]),
                    None => false,
                },
                "sleep" => match num(args.next()) {
                    Some(ms) => {
                        thread::sleep(Duration::from_millis(ms as u64));
                        true
                    }
                    None => false,
                },
                "pos" => {
                    let (x, y) = pos();
                    println!("cursor ({x}, {y})");
                    true
                }
                _ => false,
            };
            if !ok {
                eprintln!("step {step:?} failed or has bad arguments");
                return ExitCode::FAILURE;
            }
        }
        ExitCode::SUCCESS
    }
}
