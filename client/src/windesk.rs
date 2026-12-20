//! Windows desktops for the turns of the user's client and the lock screen
//! helper (see `turn`): which desktop gets the input, whether this process
//! is in the session at the console, whether the helper's service runs, and
//! following the input desktop on the injecting thread (the helper).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GENERIC_ALL, HANDLE};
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
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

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
/// user's desktop gets the input in this session.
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
            on_console(),
        )
    }
}

/// The lock screen helper's turn: while another desktop than the user's gets
/// the input in the session at the console.
pub(crate) struct AgentTurn;

impl Turn for AgentTurn {
    fn mine(&self) -> bool {
        turn::mine(Who::Agent, input_desktop().as_deref(), on_console())
    }
}

/// The desktop the injecting thread of the lock screen helper is on, kept
/// the one that gets the input: `SendInput` reaches only the desktop of the
/// thread that calls it.
pub(crate) struct Follow {
    desk: HDESK,
    name: String,
}

// SAFETY: the desktop handle is a plain kernel handle; only the thread
// that owns the `Follow` sets it.
unsafe impl Send for Follow {}

impl Follow {
    pub(crate) fn new() -> Follow {
        Follow {
            desk: std::ptr::null_mut(),
            name: String::new(),
        }
    }

    /// Moves the calling thread to the input desktop if that changed; true
    /// while that is another desktop than the user's, where the helper
    /// injects. Logs each move and each failure to move.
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
        self.injects()
    }

    fn injects(&self) -> bool {
        !self.name.is_empty() && !self.name.eq_ignore_ascii_case(turn::USER_DESKTOP)
    }
}
