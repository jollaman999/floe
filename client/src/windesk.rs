//! Windows desktops for the turns of the user's client and the lock screen
//! helper (see `turn`): which desktop gets the input, whether the window in
//! front there drops the user's client's input, whether this process is in
//! the session at the console, whether the helper's service runs, and
//! following the input desktop on the injecting thread (the helper).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSGetActiveConsoleSessionId,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, HDESK, OpenInputDesktop,
    SetThreadDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use crate::session::Turn;
use crate::turn::{self, Who};

/// The service that starts the lock screen helper.
pub const SERVICE: &str = "Floe";

/// How long the user's client takes the service's state as it last saw it.
const SERVICE_CHECK_EVERY: Duration = Duration::from_secs(2);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The input desktop, opened with `access`; `None` when this process may
/// not open it (a secure desktop, for a user's process).
fn open_input(access: u32) -> Option<HDESK> {
    // SAFETY: a plain call; the handle is the caller's to close.
    let desk = unsafe { OpenInputDesktop(0, 0, access) };
    (!desk.is_null()).then_some(desk)
}

/// The name of the desktop `desk`.
fn name_of(desk: HDESK) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    // SAFETY: the buffer is as long as said; `desk` is open.
    let ok = unsafe {
        GetUserObjectInformationW(
            desk as HANDLE,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// The name of the desktop that gets the input, if this process may open it.
pub(crate) fn input_desktop() -> Option<String> {
    let desk = open_input(DESKTOP_READOBJECTS)?;
    let name = name_of(desk);
    // SAFETY: opened above, not set on any thread.
    unsafe { CloseDesktop(desk) };
    name
}

/// The integrity level of the process `pid`; `None` when this process may
/// not read it.
fn level_of(pid: u32) -> Option<u32> {
    // SAFETY: the handles are closed before returning; the label is read
    // from the buffer it was written into, whose alignment fits it, and its
    // SID points into that buffer.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut token = std::ptr::null_mut();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token) != 0;
        CloseHandle(process);
        if !opened {
            return None;
        }
        let mut buf = [0u64; 16];
        let mut needed = 0u32;
        let read = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut needed,
        ) != 0;
        CloseHandle(token);
        if !read {
            return None;
        }
        let label = &*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        let count = *GetSidSubAuthorityCount(label.Label.Sid);
        if count == 0 {
            return None;
        }
        Some(*GetSidSubAuthority(label.Label.Sid, u32::from(count - 1)))
    }
}

/// Whether the window in front on the calling thread's desktop drops the
/// user's client's input (see `turn::raised`). No window in front: no.
pub(crate) fn front_raised() -> bool {
    // SAFETY: plain calls; the window may go away, which only makes the
    // process id 0.
    let window = unsafe { GetForegroundWindow() };
    if window.is_null() {
        return false;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    pid != 0 && turn::raised(level_of(pid))
}

/// Whether this process is in the session at the console.
pub(crate) fn on_console() -> bool {
    let mut mine = 0u32;
    // SAFETY: plain calls.
    let known = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut mine) } != 0;
    known && mine == unsafe { WTSGetActiveConsoleSessionId() }
}

/// Whether the lock screen helper's service runs. Any user may ask.
pub fn service_running() -> bool {
    let name = wide(SERVICE);
    // SAFETY: the handles are closed before returning; the status is
    // written into a local.
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return false;
        }
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
        let running = !svc.is_null() && {
            let mut st: SERVICE_STATUS = std::mem::zeroed();
            let ok = QueryServiceStatus(svc, &mut st) != 0;
            CloseServiceHandle(svc);
            ok && st.dwCurrentState == SERVICE_RUNNING
        };
        CloseServiceHandle(scm);
        running
    }
}

/// The user's client's turn: always without the service, else while the
/// user's desktop gets the input in this session and no window in front
/// there drops this client's input.
pub(crate) struct UserTurn {
    /// When the service was looked at, and whether it ran.
    service: Mutex<Option<(Instant, bool)>>,
}

impl UserTurn {
    pub(crate) fn new() -> UserTurn {
        UserTurn {
            service: Mutex::new(None),
        }
    }

    fn service(&self) -> bool {
        let mut s = self.service.lock().unwrap_or_else(|e| e.into_inner());
        match *s {
            Some((at, on)) if at.elapsed() < SERVICE_CHECK_EVERY => on,
            _ => {
                let on = service_running();
                *s = Some((Instant::now(), on));
                on
            }
        }
    }
}

impl Turn for UserTurn {
    fn mine(&self) -> bool {
        let service = self.service();
        if !service {
            return true;
        }
        turn::mine(
            Who::User { service },
            input_desktop().as_deref(),
            front_raised(),
            on_console(),
        )
    }
}

/// The lock screen helper's turn: while another desktop than the user's, or
/// a window in front on the user's that drops the user's client's input,
/// gets the input in the session at the console.
pub(crate) struct AgentTurn;

impl Turn for AgentTurn {
    fn mine(&self) -> bool {
        turn::mine(
            Who::Agent,
            input_desktop().as_deref(),
            front_raised(),
            on_console(),
        )
    }
}

/// The desktop the injecting thread of the lock screen helper is on, kept
/// the one that gets the input: `SendInput` reaches only the desktop of the
/// thread that calls it.
pub(crate) struct Follow {
    desk: HDESK,
    name: String,
    /// On the user's desktop: whether the window in front was last seen
    /// dropping the user's client's input.
    raised: bool,
}

// SAFETY: the desktop handle is a plain kernel handle; only the thread
// that owns the `Follow` sets it.
unsafe impl Send for Follow {}

impl Follow {
    pub(crate) fn new() -> Follow {
        Follow {
            desk: std::ptr::null_mut(),
            name: String::new(),
            raised: false,
        }
    }

    /// Moves the calling thread to the input desktop if that changed; true
    /// while that is another desktop than the user's, or the user's with a
    /// window in front that drops the user's client's input: where the
    /// helper injects. Logs each move, each failure to move, and each such
    /// window coming to and leaving the front.
    pub(crate) fn step(&mut self) -> bool {
        let Some(desk) = open_input(GENERIC_ALL) else {
            return false;
        };
        let name = name_of(desk).unwrap_or_default();
        if name == self.name {
            // SAFETY: opened above, not set on any thread.
            unsafe { CloseDesktop(desk) };
            return self.injects();
        }
        // SAFETY: this thread has no windows or hooks, which would keep it
        // on its desktop. The one it leaves is closed once it is off it.
        if unsafe { SetThreadDesktop(desk) } == 0 {
            eprintln!(
                "{} client: cannot move to the desktop {name:?}: {}",
                crate::APP,
                std::io::Error::last_os_error()
            );
            unsafe { CloseDesktop(desk) };
            return false;
        }
        eprintln!("{} client: on the desktop {name:?}", crate::APP);
        if !self.desk.is_null() {
            unsafe { CloseDesktop(self.desk) };
        }
        self.desk = desk;
        self.name = name;
        self.raised = false;
        self.injects()
    }

    fn injects(&mut self) -> bool {
        if self.name.is_empty() {
            return false;
        }
        if !self.name.eq_ignore_ascii_case(turn::USER_DESKTOP) {
            return true;
        }
        let raised = front_raised();
        if raised != self.raised {
            self.raised = raised;
            if raised {
                eprintln!(
                    "{} client: a window above the user's integrity level is in front: \
                     injecting on the desktop {:?}",
                    crate::APP,
                    self.name
                );
            } else {
                eprintln!(
                    "{} client: no window above the user's integrity level is in front any \
                     more: leaving the desktop {:?} to the user's client",
                    crate::APP,
                    self.name
                );
            }
        }
        raised
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_reads_its_own_integrity_level() {
        // SAFETY: a plain call.
        let level = level_of(unsafe { GetCurrentProcessId() });
        assert!(
            matches!(level, Some(0x1000 | 0x2000 | 0x2100 | 0x3000 | 0x4000)),
            "{level:?}"
        );
    }

    /// Run by hand with `FLOE_EXPECT_RAISED=0|1` and the window in front
    /// that is to be (or not to be) above the user's integrity level.
    #[test]
    #[ignore]
    fn the_window_in_front_is_raised_as_expected() {
        let expected = std::env::var("FLOE_EXPECT_RAISED").expect("FLOE_EXPECT_RAISED") == "1";
        assert_eq!(front_raised(), expected);
    }
}
