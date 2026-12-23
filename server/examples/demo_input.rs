//! The Windows guest's hands for the hero GIF (`scripts/demo-gif/kvm/guest.py`):
//! places windows and plays a timed list of mouse and keyboard events with
//! `SendInput`, so the server sees ordinary input. A program of its own because
//! PowerShell's `Add-Type` compiles C# into a DLL with a random name, which
//! antivirus programs stop.
//!
//! Usage: demo_input STEP ARGS
//!   noaccel                 pointer acceleration off, speed 10 (until logoff)
//!   find PART [SKIP]        print the first visible window whose title contains PART, other
//!                           than the window SKIP (0: none)
//!   move HWND X Y W H       move and size a window
//!   front HWND              bring a window to the front
//!   park HWND               put a window off screen without activating it
//!   cursor X Y              set the cursor
//!   play EVENTS SLOT [GO [SLOT2]]
//!                           play the events in the file EVENTS (when the file GO
//!                           appears, if given); SLOT is the window kinds 4 and 5 show and park,
//!                           SLOT2 the one kinds 6 and 7 do
//!
//! EVENTS has one event per line, `MS KIND A B`, MS from the start of the play:
//! kind 0 relative move (A, B), 1 key (VK A, B 1 down 0 up), 2 a button
//! (A 1 left down, 0 left up, 3 right down, 2 right up), 3 set the cursor to (A, B), 4 show SLOT at (A, B) in front,
//! 5 park SLOT, 6 show SLOT2 at (A, B) in front, 7 park SLOT2.

/// The events of an EVENTS file, `[ms, kind, a, b]` each.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse(text: &str) -> Result<Vec<[i32; 4]>, String> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.is_empty() {
            continue;
        }
        if f.len() != 4 {
            return Err(format!("line {}: {} fields, not 4", i + 1, f.len()));
        }
        let mut e = [0i32; 4];
        for (v, s) in e.iter_mut().zip(&f) {
            *v = s
                .parse()
                .map_err(|_| format!("line {}: {s:?} is not a number", i + 1))?;
        }
        if !(0..=7).contains(&e[1]) {
            return Err(format!("line {}: no event kind {}", i + 1, e[1]));
        }
        out.push(e);
    }
    Ok(out)
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    imp::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("demo_input only runs on Windows");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::path::Path;
    use std::process::ExitCode;
    use std::thread;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
        MOUSEEVENTF_RIGHTUP, MOUSEINPUT, SendInput,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, IsWindowVisible, MoveWindow, SPI_SETMOUSE, SPI_SETMOUSESPEED,
        SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW, SetCursorPos, SetForegroundWindow,
        SetWindowPos, SystemParametersInfoW,
    };
    use windows_sys::core::BOOL;

    fn send(input: INPUT) {
        unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
    }

    fn mouse(dx: i32, dy: i32, flags: u32) {
        send(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }

    fn key(vk: u16, down: bool) {
        send(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if down { 0 } else { KEYEVENTF_KEYUP },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }

    fn park(h: HWND) {
        unsafe {
            SetWindowPos(
                h,
                std::ptr::null_mut(),
                3000,
                20,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
    }

    struct Search {
        part: String,
        skip: HWND,
        found: HWND,
    }

    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        let s = unsafe { &mut *(l as *mut Search) };
        if unsafe { IsWindowVisible(h) } == 0 || h == s.skip {
            return 1;
        }
        let mut buf = [0u16; 256];
        let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) };
        if String::from_utf16_lossy(&buf[..n.max(0) as usize]).contains(&s.part) {
            s.found = h;
            return 0;
        }
        1
    }

    fn find(part: &str, skip: HWND) -> HWND {
        let mut s = Search {
            part: part.to_owned(),
            skip,
            found: std::ptr::null_mut(),
        };
        unsafe { EnumWindows(Some(each), &mut s as *mut Search as LPARAM) };
        s.found
    }

    fn show(h: HWND, x: i32, y: i32) {
        unsafe {
            SetWindowPos(
                h,
                std::ptr::null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            SetForegroundWindow(h);
        }
    }

    fn play(events: &[[i32; 4]], slot: HWND, slot2: HWND) {
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        let start = Instant::now();
        for &[t, k, a, b] in events {
            loop {
                let left = f64::from(t) - start.elapsed().as_secs_f64() * 1000.0;
                if left <= 0.0 {
                    break;
                }
                // Sleep only well ahead: a sleep may last a whole timer tick (15.6 ms).
                if left > 20.0 {
                    thread::sleep(Duration::from_millis(1));
                } else {
                    std::hint::spin_loop();
                }
            }
            match k {
                0 => mouse(a, b, MOUSEEVENTF_MOVE),
                1 => key(a as u16, b == 1),
                2 => mouse(
                    0,
                    0,
                    match a {
                        1 => MOUSEEVENTF_LEFTDOWN,
                        3 => MOUSEEVENTF_RIGHTDOWN,
                        2 => MOUSEEVENTF_RIGHTUP,
                        _ => MOUSEEVENTF_LEFTUP,
                    },
                ),
                3 => unsafe {
                    SetCursorPos(a, b);
                },
                4 => show(slot, a, b),
                5 => park(slot),
                6 => show(slot2, a, b),
                _ => park(slot2),
            }
        }
    }

    fn num(s: Option<String>) -> Option<i32> {
        s?.parse().ok()
    }

    fn hwnd(s: Option<String>) -> Option<HWND> {
        Some(s?.parse::<isize>().ok()? as HWND)
    }

    pub fn main() -> ExitCode {
        let mut args = std::env::args().skip(1);
        let step = args.next().unwrap_or_default();
        let ok = match step.as_str() {
            "noaccel" => unsafe {
                let mut accel = [0i32; 3];
                SystemParametersInfoW(SPI_SETMOUSE, 0, accel.as_mut_ptr() as *mut c_void, 0);
                SystemParametersInfoW(SPI_SETMOUSESPEED, 0, 10 as *mut c_void, 0);
                true
            },
            "find" => match args.next() {
                Some(part) => {
                    let skip = hwnd(args.next()).unwrap_or(std::ptr::null_mut());
                    println!("{}", find(&part, skip) as isize);
                    true
                }
                None => false,
            },
            "move" => match (
                hwnd(args.next()),
                num(args.next()),
                num(args.next()),
                num(args.next()),
                num(args.next()),
            ) {
                (Some(h), Some(x), Some(y), Some(w), Some(hh)) => {
                    unsafe { MoveWindow(h, x, y, w, hh, 1) };
                    true
                }
                _ => false,
            },
            "front" => match hwnd(args.next()) {
                Some(h) => {
                    unsafe { SetForegroundWindow(h) };
                    true
                }
                None => false,
            },
            "park" => match hwnd(args.next()) {
                Some(h) => {
                    park(h);
                    true
                }
                None => false,
            },
            "cursor" => match (num(args.next()), num(args.next())) {
                (Some(x), Some(y)) => {
                    unsafe { SetCursorPos(x, y) };
                    true
                }
                _ => false,
            },
            "play" => match (args.next(), hwnd(args.next())) {
                (Some(file), Some(slot)) => {
                    let events = match std::fs::read_to_string(&file)
                        .map_err(|e| e.to_string())
                        .and_then(|t| super::parse(&t))
                    {
                        Ok(ev) => ev,
                        Err(e) => {
                            eprintln!("{file}: {e}");
                            return ExitCode::FAILURE;
                        }
                    };
                    let go = args.next();
                    let slot2 = hwnd(args.next()).unwrap_or(std::ptr::null_mut());
                    if let Some(go) = go {
                        while !Path::new(&go).exists() {
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                    play(&events, slot, slot2);
                    true
                }
                _ => false,
            },
            _ => false,
        };
        if !ok {
            eprintln!("step {step:?} is unknown or has bad arguments");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn parses_events() {
        assert_eq!(
            parse("0 3 260 640\n\n12 0 -3 1\r\n40 1 17 0\n").unwrap(),
            vec![[0, 3, 260, 640], [12, 0, -3, 1], [40, 1, 17, 0]]
        );
    }

    #[test]
    fn rejects_bad_lines() {
        assert_eq!(parse("0 3 260").unwrap_err(), "line 1: 3 fields, not 4");
        assert_eq!(
            parse("0 0 1 1\n5 x 1 1").unwrap_err(),
            "line 2: \"x\" is not a number"
        );
        assert_eq!(parse("0 8 1 1").unwrap_err(), "line 1: no event kind 8");
    }
}
