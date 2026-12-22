//! Windows desktops for the turns of the user's client and the input
//! helper (see `turn`): which desktop gets the input, whether the window in
//! front there or the one under the cursor drops the user's client's input,
//! whether this process is in the session at the console or one used from
//! another computer, whether the helper's service runs, and following the
//! input desktop on the injecting thread (the helper).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, HWND, POINT};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSClientProtocolType,
    WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
    SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS_PROCESS, SERVICE_STOP_PENDING, SERVICE_STOPPED,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetThreadDesktop, GetUserObjectInformationW, HDESK,
    OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId,
    SM_REMOTESESSION, WindowFromPoint,
};

use crate::session::Turn;
use crate::turn::{self, Who};

/// The service that starts the input helper.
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
pub fn input_desktop() -> Option<String> {
    let desk = open_input(DESKTOP_READOBJECTS)?;
    let name = name_of(desk);
    // SAFETY: opened above, not set on any thread.
    unsafe { CloseDesktop(desk) };
    name
}

/// The name of the desktop the calling thread is on: the one its
/// `SendInput` reaches.
pub(crate) fn thread_desktop() -> Option<String> {
    // SAFETY: plain calls; the handle is the thread's and not closed.
    let desk = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    if desk.is_null() {
        return None;
    }
    name_of(desk)
}

/// How long the integrity level of a process is taken as read: the input
/// thread asks for the window in front and the one under the cursor with
/// every batch of moves, and a process keeps its level.
const LEVEL_KEPT: std::time::Duration = std::time::Duration::from_secs(2);

/// The integrity level of the process `pid`; `None` when this process may
/// not read it. Read again once `LEVEL_KEPT` passed.
fn level_of(pid: u32) -> Option<u32> {
    use std::sync::Mutex;
    use std::time::Instant;
    static SEEN: Mutex<Vec<(u32, Option<u32>, Instant)>> = Mutex::new(Vec::new());
    let now = Instant::now();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.retain(|(_, _, at)| now.duration_since(*at) < LEVEL_KEPT);
    if let Some((_, level, _)) = seen.iter().find(|(p, _, _)| *p == pid) {
        return *level;
    }
    let level = read_level_of(pid);
    if seen.len() >= 16 {
        seen.remove(0);
    }
    seen.push((pid, level, now));
    level
}

/// [`level_of`], read from the process token.
fn read_level_of(pid: u32) -> Option<u32> {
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

/// The integrity level of the process of `window` as `turn::dropped`
/// takes it: `None` for no window.
fn window_level(window: HWND) -> Option<Option<u32>> {
    if window.is_null() {
        return None;
    }
    let mut pid = 0u32;
    // SAFETY: a plain call; the window may go away, which only makes the
    // process id 0.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    (pid != 0).then(|| level_of(pid))
}

/// The window in front on the calling thread's desktop.
fn front_level() -> Option<Option<u32>> {
    // SAFETY: a plain call.
    window_level(unsafe { GetForegroundWindow() })
}

/// The window under the cursor on the calling thread's desktop.
fn under_cursor_level() -> Option<Option<u32>> {
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: the point is written into a local.
    if unsafe { GetCursorPos(&mut at) } == 0 {
        return None;
    }
    // SAFETY: a plain call.
    window_level(unsafe { WindowFromPoint(at) })
}

/// Whether the window in front on the calling thread's desktop drops the
/// user's client's input (see `turn::raised`). No window in front: no.
pub fn front_raised() -> bool {
    front_level().is_some_and(turn::raised)
}

/// Whether the window in front on the calling thread's desktop, or the one
/// under the cursor, drops the user's client's input (see `turn::dropped`):
/// keys go to the one, clicks and the wheel to the other.
pub fn input_raised() -> bool {
    turn::dropped(front_level(), under_cursor_level())
}

/// [`input_raised`] as the turns take it (see `turn::Steady`), the same
/// in both sides. Logs each change it takes, and with `FLOE_LOG=debug`
/// each one it does not take yet, with the windows it saw.
fn steady_raised() -> bool {
    static STEADY: Mutex<turn::Steady> = Mutex::new(turn::Steady::new());
    let raised = input_raised();
    let mut steady = STEADY.lock().unwrap_or_else(|e| e.into_inner());
    let (before, changing) = (steady.raised(), steady.changing());
    // While a mouse button is held (a drag, a stroke) the turn stays: the
    // side taking it over would start with the button let go of, and the
    // drag would drop. The change is taken once the buttons are up. Not
    // with a window above the user's level in front: the user's Floe then
    // reads no button held (the state of a higher process is hidden from
    // it) while the helper reads it held, so each would wait for the other
    // and the input would go nowhere; and the user's Floe could not put the
    // release in anyway. Both sides see that window in front alike, and the
    // helper takes the turn, button and all.
    if button_held() && !front_raised() {
        return before;
    }
    let taken = steady.step(raised, Instant::now());
    if taken != before {
        eprintln!(
            "{} client: a window above the user's integrity level {} the front or the cursor \
             ({})",
            crate::APP,
            if taken { "came to" } else { "left" },
            input_words()
        );
    } else if steady.changing() && !changing && proto::status::verbose() {
        eprintln!(
            "{} client: a window above the user's integrity level {} the front or the cursor, \
             not taken until it holds for {} ms ({})",
            crate::APP,
            if raised { "came to" } else { "left" },
            turn::STEADY.as_millis(),
            input_words()
        );
    }
    taken
}

/// Whether a mouse button is down on the input desktop, as Windows has it
/// (Floe's own injected presses included).
fn button_held() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    // SAFETY: plain calls; the high bit is "down now".
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
        .into_iter()
        .any(|k| unsafe { GetAsyncKeyState(k as i32) } < 0)
}

/// The window in front and the one under the cursor, with their process
/// and its integrity level, for the log.
fn input_words() -> String {
    fn words(window: HWND) -> String {
        if window.is_null() {
            return "none".into();
        }
        let mut pid = 0u32;
        // SAFETY: a plain call.
        unsafe { GetWindowThreadProcessId(window, &mut pid) };
        match level_of(pid) {
            Some(level) => format!("pid {pid} at {level:#x}"),
            None => format!("pid {pid}, level not readable"),
        }
    }
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: plain calls; the point is written into a local.
    let under = if unsafe { GetCursorPos(&mut at) } != 0 {
        unsafe { WindowFromPoint(at) }
    } else {
        std::ptr::null_mut()
    };
    format!(
        "in front: {}, under the cursor: {}",
        words(unsafe { GetForegroundWindow() }),
        words(under)
    )
}

/// Whether this process is in the session at the console.
pub(crate) fn on_console() -> bool {
    let mut mine = 0u32;
    // SAFETY: plain calls.
    let known = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut mine) } != 0;
    known && mine == unsafe { WTSGetActiveConsoleSessionId() }
}

/// Whether this session is used from another computer (see
/// `proto::remote`): `SM_REMOTESESSION`, or a client protocol other than
/// the console's.
pub(crate) fn remote_session() -> bool {
    // SAFETY: a plain call.
    let metric = unsafe { GetSystemMetrics(SM_REMOTESESSION) };
    let mut buf: *mut u16 = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: Windows allocates the buffer, read as the USHORT it holds when
    // long enough, and freed here.
    let protocol = unsafe {
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSClientProtocolType,
            &mut buf,
            &mut len,
        ) == 0
            || buf.is_null()
        {
            None
        } else {
            let p = (len as usize >= size_of::<u16>()).then(|| *buf);
            WTSFreeMemory(buf.cast());
            p
        }
    };
    proto::remote::windows(metric, protocol)
}

/// The state of the input helper's service (`SERVICE_RUNNING` and so on)
/// and the id of its process (0 while none runs), or why it cannot be
/// read. Any user may ask.
fn service_state() -> Result<(u32, u32), String> {
    let name = wide(SERVICE);
    // SAFETY: the handles are closed before returning; the status is
    // written into a local as long as said.
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(format!(
                "the service manager: {}",
                std::io::Error::last_os_error()
            ));
        }
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
        let state = if svc.is_null() {
            Err(std::io::Error::last_os_error().to_string())
        } else {
            let mut st: SERVICE_STATUS_PROCESS = std::mem::zeroed();
            let mut needed = 0u32;
            let ok = QueryServiceStatusEx(
                svc,
                SC_STATUS_PROCESS_INFO,
                (&raw mut st).cast(),
                std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            ) != 0;
            let state = if ok {
                Ok((st.dwCurrentState, st.dwProcessId))
            } else {
                Err(std::io::Error::last_os_error().to_string())
            };
            CloseServiceHandle(svc);
            state
        };
        CloseServiceHandle(scm);
        state
    }
}

/// Whether the input helper's service runs. Any user may ask.
pub fn service_running() -> bool {
    service_state().is_ok_and(|(state, _)| state == SERVICE_RUNNING)
}

/// What `state` (see [`service_state`]) is, in words.
fn service_words(state: &Result<(u32, u32), String>) -> String {
    match state {
        Ok((SERVICE_RUNNING, pid)) => format!("runs (process {pid})"),
        Ok((SERVICE_STOPPED, _)) => "is stopped".into(),
        Ok((SERVICE_START_PENDING, _)) => "is starting".into(),
        Ok((SERVICE_STOP_PENDING, _)) => "is stopping".into(),
        Ok((s, _)) => format!("is in state {s}"),
        Err(e) => format!("cannot be read ({e})"),
    }
}

/// Whether the input helper's service runs, as this side last looked:
/// both sides look the same way, so that they take turns only while it
/// runs (see `turn`). The helper looks for its own service: the process
/// it first saw running (see `turn::own_service`). Logs each change.
struct ServiceSeen {
    /// When the service was looked at, and what it was then.
    seen: Mutex<Option<(Instant, Result<(u32, u32), String>)>>,
    /// For the helper: whether the service it looks for is its own, and
    /// the id of that one's process once seen.
    own: Option<Mutex<Option<u32>>>,
}

impl ServiceSeen {
    fn new(own: bool) -> ServiceSeen {
        ServiceSeen {
            seen: Mutex::new(None),
            own: own.then(|| Mutex::new(None)),
        }
    }

    fn running(&self) -> bool {
        let mut s = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let state = match &*s {
            Some((at, state)) if at.elapsed() < SERVICE_CHECK_EVERY => state.clone(),
            _ => {
                let state = service_state();
                if s.as_ref().is_none_or(|(_, was)| *was != state) {
                    eprintln!(
                        "{} client: the input helper's service {}",
                        crate::APP,
                        service_words(&state)
                    );
                }
                *s = Some((Instant::now(), state.clone()));
                state
            }
        };
        let (running, pid) = match state {
            Ok((state, pid)) => (state == SERVICE_RUNNING, pid),
            Err(_) => (false, 0),
        };
        let Some(own) = &self.own else {
            return running;
        };
        let mut own = own.lock().unwrap_or_else(|e| e.into_inner());
        let mine = turn::own_service(running, pid, &mut own);
        if running && !mine {
            log_other_service(own.unwrap_or_default(), pid);
        }
        mine
    }
}

/// Says once per process id that another service process than the one
/// that started this helper runs.
fn log_other_service(own: u32, other: u32) {
    static TOLD: Mutex<u32> = Mutex::new(0);
    let mut told = TOLD.lock().unwrap_or_else(|e| e.into_inner());
    if *told == other {
        return;
    }
    *told = other;
    eprintln!(
        "{} client: the input helper's service runs as another process ({other}) than the \
         one that started this helper ({own}): leaving the turns to the helper it started",
        crate::APP
    );
}

/// The user's client's turn: always without the service, else while the
/// user's desktop gets the input in this session and no window in front
/// there or under the cursor drops this client's input.
pub(crate) struct UserTurn {
    service: ServiceSeen,
}

impl UserTurn {
    pub(crate) fn new() -> UserTurn {
        UserTurn {
            service: ServiceSeen::new(false),
        }
    }
}

impl Turn for UserTurn {
    fn mine(&self) -> bool {
        let service = self.service.running();
        if !service {
            return true;
        }
        turn::mine(
            Who::User { service },
            input_desktop().as_deref(),
            steady_raised(),
            on_console(),
        )
    }

    fn stays(&self) -> bool {
        turn::stays(
            Who::User {
                service: self.service.running(),
            },
            on_console(),
        )
    }
}

/// The input helper's turn: while the service that started it runs and
/// another desktop
/// than the user's, or a window in front on the user's or under the cursor
/// there that drops the user's client's input, gets the input in the
/// session at the console.
pub(crate) struct AgentTurn {
    service: ServiceSeen,
}

impl AgentTurn {
    pub(crate) fn new() -> AgentTurn {
        AgentTurn {
            service: ServiceSeen::new(true),
        }
    }
}

impl Turn for AgentTurn {
    fn mine(&self) -> bool {
        let service = self.service.running();
        if !service {
            return false;
        }
        turn::mine(
            Who::Agent { service },
            input_desktop().as_deref(),
            steady_raised(),
            on_console(),
        )
    }

    fn stays(&self) -> bool {
        turn::stays(
            Who::Agent {
                service: self.service.running(),
            },
            on_console(),
        )
    }
}

/// The desktop the injecting thread of the input helper is on, kept
/// the one that gets the input: `SendInput` reaches only the desktop of the
/// thread that calls it.
pub(crate) struct Follow {
    desk: HDESK,
    name: String,
    /// On the user's desktop: whether the window in front or under the
    /// cursor was last seen dropping the user's client's input.
    raised: bool,
    /// The input desktop could not be opened last time (logged once).
    unopened: bool,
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
            unopened: false,
        }
    }

    /// The name of the desktop the thread was last moved to.
    pub(crate) fn desktop(&self) -> &str {
        &self.name
    }

    /// Moves the calling thread to the input desktop if that changed; true
    /// while that is another desktop than the user's, or the user's with a
    /// window in front or under the cursor that drops the user's client's
    /// input: where the helper injects. Logs each move, each failure to
    /// move, and each such window coming and going.
    pub(crate) fn step(&mut self) -> bool {
        let Some(desk) = open_input(GENERIC_ALL) else {
            if !self.unopened {
                self.unopened = true;
                eprintln!(
                    "{} client: cannot open the input desktop: {} (not injecting until it opens)",
                    crate::APP,
                    std::io::Error::last_os_error()
                );
            }
            return false;
        };
        if self.unopened {
            self.unopened = false;
            eprintln!("{} client: the input desktop opens again", crate::APP);
        }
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
        eprintln!(
            "{} client: on the desktop {name:?} (thread {})",
            crate::APP,
            // SAFETY: a plain call.
            unsafe { GetCurrentThreadId() }
        );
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
        let raised = steady_raised();
        if raised != self.raised {
            self.raised = raised;
            if raised {
                eprintln!(
                    "{} client: a window above the user's integrity level is in front or under \
                     the cursor: injecting on the desktop {:?}",
                    crate::APP,
                    self.name
                );
            } else {
                eprintln!(
                    "{} client: no window above the user's integrity level is in front or under \
                     the cursor any more: leaving the desktop {:?} to the user's client",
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
