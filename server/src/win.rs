//! Windows input capture: low-level mouse and keyboard hooks and a message-only
//! window for the statistics timer, all on one dedicated thread. While remote,
//! each hooked mouse move is swallowed and sent (see `pointer`).

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::{BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, Msg};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSClientProtocolType,
    WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSRegisterSessionNotification,
    WTSSessionInfoEx, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_KEYUP, LASTINPUTINFO, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    SendInput, VK_ESCAPE,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputBuffer, GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP,
    RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE,
    RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND, FindWindowExW, GetClassNameW,
    GetCursorPos, GetMessageTime, GetMessageW, GetSystemMetrics, GetWindowThreadProcessId,
    HC_ACTION, HHOOK, HWND_MESSAGE, HWND_TOPMOST, IsWindow, KBDLLHOOKSTRUCT, KillTimer,
    LLKHF_EXTENDED, LLKHF_UP, LWA_ALPHA, MA_NOACTIVATE, MONITORINFOF_PRIMARY, MSG, MSLLHOOKSTRUCT,
    PM_NOREMOVE, PM_QS_SENDMESSAGE, PeekMessageW, PostMessageW, PostThreadMessageW,
    RegisterClassExW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_REMOTESESSION, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursor, SetCursorPos,
    SetLayeredWindowAttributes, SetTimer, SetWindowPos, SetWindowsHookExW, ShowWindow,
    UnhookWindowsHookEx, UnregisterClassW, WH_KEYBOARD_LL, WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT,
    WM_APP, WM_INPUT, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
    WM_TIMER, WM_WTSSESSION_CHANGE, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WTS_SESSION_LOCK,
    WTS_SESSION_UNLOCK, WindowFromPoint, XBUTTON1, XBUTTON2,
};

use crate::crossing;
use crate::edge::Rect;
use crate::engine::{Desktop, Engine, InputDesktop, Out};
use crate::helper::{self, Answer, INJECTED, INJECTED_SINK, Relay};
use crate::layout::{self, Entry, Plan, Root};
use crate::pointer::{self, Anchor};
use crate::session_lock;
use crate::{Capture, CaptureParams, Event, MotionOut, ServerError, SinkSlot};

/// Posted to the capture thread to end it.
const WM_STOP: u32 = WM_APP + 1;
/// Asks the capture thread to put its keyboard hook in front again.
const WM_REHOOK: u32 = WM_APP + 2;
/// While remote, how far the server's cursor may wander from the anchor
/// before it is put back.
const RECENTER_AT: i32 = 200;
/// How long the cursor stays where it went over to a client for the veil to
/// blank it (see [`Ctx::hold_pending`]) before the hook puts it on the
/// anchor anyway.
const BLANK_WAIT: Duration = Duration::from_millis(50);
/// Remote moves are the moves Windows makes of the server's own cursor, with
/// its pointer speed, "Enhance pointer precision" and sub-pixel remainder,
/// as the user feels them locally. Raw Input counts are only the fallback,
/// asked of Windows only when this is false.
const MOVES_FROM_HOOK: bool = true;
/// Shows (wparam 1) or hides (0) the veil that hides the server's cursor.
const WM_VEIL: u32 = WM_APP + 4;
/// Asks the capture thread to let go here of the buttons of a file drag
/// carried to the client ([`CARRIED`]); see [`let_go_of_carried_drag`].
const WM_DRAG_UP: u32 = WM_APP + 5;
/// Asks the capture thread to hand the server sink its queued calls, after
/// the hook that queued them put the cursor where they belong.
const WM_SINK: u32 = WM_APP + 6;
/// Posted by the session thread (see [`watch_session`]): the session just
/// came to hold the cursor on the server, bring it back.
const WM_SESSION: u32 = WM_APP + 7;
/// Asks the capture thread to put in [`VK_NOTHING`] (see
/// [`Engine::take_lone_modifier`]).
const WM_LONE_MODIFIER: u32 = WM_APP + 8;
/// Posted as the drag source reports files: see [`Ctx::files_told`].
const WM_FILES: u32 = WM_APP + 9;
/// Asks the capture thread for the press [`press_again`] is asked for.
const WM_PRESS: u32 = WM_APP + 10;
/// A virtual key that means nothing, to any program: with it in between,
/// Alt or the Windows key going down and up opens no menu.
const VK_NOTHING: u16 = 0xE8;
/// How often the session thread looks at the session.
const SESSION_EVERY: Duration = Duration::from_secs(1);
/// The `SendInput` up of each button: button, flags, `mouseData`.
const BUTTON_UPS: [(u8, u32, u32); 5] = [
    (BUTTON_LEFT, MOUSEEVENTF_LEFTUP, 0),
    (BUTTON_MIDDLE, MOUSEEVENTF_MIDDLEUP, 0),
    (BUTTON_RIGHT, MOUSEEVENTF_RIGHTUP, 0),
    (BUTTON_BACK, MOUSEEVENTF_XUP, XBUTTON1 as u32),
    (BUTTON_FORWARD, MOUSEEVENTF_XUP, XBUTTON2 as u32),
];
/// The `SendInput` down of each button, as [`BUTTON_UPS`].
const BUTTON_DOWNS: [(u8, u32, u32); 5] = [
    (BUTTON_LEFT, MOUSEEVENTF_LEFTDOWN, 0),
    (BUTTON_MIDDLE, MOUSEEVENTF_MIDDLEDOWN, 0),
    (BUTTON_RIGHT, MOUSEEVENTF_RIGHTDOWN, 0),
    (BUTTON_BACK, MOUSEEVENTF_XDOWN, XBUTTON1 as u32),
    (BUTTON_FORWARD, MOUSEEVENTF_XDOWN, XBUTTON2 as u32),
];
const STATS_TIMER: usize = 1;
/// While a window above this process's integrity level is in front, or may be
/// ([`helper::Ahead`]), and the cursor is here, how often the cursor is looked for at a client's
/// border (see [`Link`]).
const POLL_TIMER: usize = 2;
const POLL_EVERY_MS: u32 = 16;
/// While such a window is in front, no input helper runs and the cursor is
/// on a client: how often the server's cursor is looked at, to give it back
/// as soon as the mouse moves it (see [`Ctx::let_go_unheld`]). The veil is
/// then gone before a click, which it took.
const UNHELD_TIMER: usize = 3;
/// How many looks after another window came in front [`UNHELD_TIMER`] goes on
/// before it is asked whether that window is above this process's level: as
/// the change is told, Windows may still let the cursor be put anywhere.
const UNHELD_LOOKS: u32 = 16;
/// While the button-up that ends a carried file drag here is still to go in:
/// how often it is put in again (see [`let_go_of_carried_drag`]).
const DRAG_UP_TIMER: usize = 4;
/// How many times it is put in before that is given up, every
/// [`POLL_EVERY_MS`].
const DRAG_UP_TRIES: u32 = 60;

/// How far apart two looks at [`tick`] may be for the same moment, in ms.
const TICK: u32 = 16;

/// See [`jumps`].
const JUMP: i32 = 100;

type HookProc = unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT;

/// Makes cursor and monitor coordinates physical pixels on every monitor.
pub(crate) fn init_process() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// How long [`WinCapture::stop`] tries to get [`WM_STOP`] through.
const ASK_FOR: Duration = Duration::from_secs(2);

struct WinCapture {
    thread_id: u32,
    thread: JoinHandle<()>,
    /// Set for the thread to end at the next message it takes, whichever
    /// that is: with its queue full, [`WM_STOP`] does not get in.
    stop: Arc<AtomicBool>,
    /// [`WM_STOP`] is in the thread's queue.
    asked: AtomicBool,
}

impl WinCapture {
    /// Posts [`WM_STOP`] unless it was posted before; whether it is posted.
    fn ask(&self) -> bool {
        self.stop.store(true, Ordering::Release);
        if !self.asked.load(Ordering::Relaxed) {
            // SAFETY: a plain call; it fails with the queue full, or once
            // the thread ended.
            let posted = unsafe { PostThreadMessageW(self.thread_id, WM_STOP, 0, 0) } != 0;
            self.asked.store(posted, Ordering::Relaxed);
        }
        self.asked.load(Ordering::Relaxed)
    }
}

impl Capture for WinCapture {
    fn ask_to_stop(&self) {
        self.ask();
    }

    /// It may wait for the Terminal Services once the input is let go of.
    fn stopped(&self) -> bool {
        let over = self.thread.is_finished();
        if !over {
            self.ask();
        }
        over
    }

    fn stop(self: Box<Self>) {
        let ended = || self.thread.is_finished();
        if crate::ask_until(|| self.ask(), ended, ASK_FOR) {
            let _ = self.thread.join();
        } else {
            log!("the input capture could not be asked to stop; it ends with its next message");
        }
    }
}

pub(crate) fn start_capture(p: CaptureParams) -> Result<Box<dyn Capture>, ServerError> {
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let its = stop.clone();
    let thread = thread::Builder::new()
        .name("capture".into())
        .spawn(move || capture_thread(p, &its, ready_tx))?;
    match ready_rx.recv() {
        Ok(Ok(thread_id)) => Ok(Box::new(WinCapture {
            thread_id,
            thread,
            stop,
            asked: AtomicBool::new(false),
        })),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(ServerError::Capture(e))
        }
        Err(_) => {
            let _ = thread.join();
            Err(ServerError::Capture("capture thread exited".into()))
        }
    }
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    /// The buttons of the file drag carried to the client, as they are here.
    static CARRIED: std::cell::Cell<Carried> = const { std::cell::Cell::new(Carried::NONE) };
    /// The keyboard hook of this capture thread and the module it came from.
    /// It is installed again whenever another program may have put its own
    /// low-level keyboard hook in front of it (see [`rehook_keyboard`]).
    static KBD_HOOK: std::cell::Cell<(HHOOK, *mut c_void)> =
        const { std::cell::Cell::new((null_mut(), null_mut())) };
    /// When the last key the keyboard hook saw was pressed or let go, on
    /// [`tick`]'s clock.
    static KEY_AT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    /// The mouse hook, and the module it was installed for: put in again
    /// when Windows took it out (see [`Ctx::mouse_hook_lost`]).
    static MOUSE_HOOK: std::cell::Cell<(HHOOK, *mut c_void)> =
        const { std::cell::Cell::new((null_mut(), null_mut())) };
    /// The veil: an almost transparent window over the monitor the server's
    /// cursor is held on while remote, with no cursor shape, so the cursor
    /// does not show there (and the windows below see no hovering). It never
    /// takes the focus. Where it is shown next.
    static VEIL: std::cell::Cell<HWND> = const { std::cell::Cell::new(null_mut()) };
    static VEIL_AT: std::cell::Cell<Rect> = const {
        std::cell::Cell::new(Rect { left: 0, top: 0, right: 0, bottom: 0 })
    };
    /// The capture thread's message-only window, which the input
    /// helper sends the input to.
    static WINDOW: std::cell::Cell<HWND> = const { std::cell::Cell::new(null_mut()) };
    static LINK: RefCell<Link> = RefCell::new(Link::new());
    static LOOKER: RefCell<Looker> = const { RefCell::new(Looker::Nobody) };
}

/// Who looks at the session when a notification comes.
enum Looker {
    /// Before the message loop, and once it ended.
    Nobody,
    /// The session thread (see [`watch_session`]), woken by this. It ends
    /// once this is dropped.
    Thread(mpsc::Sender<()>),
    /// The capture thread, as there is no session thread.
    Here,
}

/// Runs `f` on the capture state unless it is missing or already borrowed.
fn with_ctx<R>(f: impl FnOnce(&mut Ctx) -> R) -> Option<R> {
    CTX.with(|c| c.try_borrow_mut().ok()?.as_mut().map(f))
}

/// Logs a line.
fn say(line: String) {
    log!("{line}");
}

/// The input helper of this computer (see `helper`), if its service
/// runs: what the server knows of it.
struct Link {
    /// The helper's window, once found.
    agent: HWND,
    /// It answered [`helper::HELLO`].
    answered: bool,
    /// The token it gave with its answer, which [`helper::RELAY`] and
    /// [`helper::WARP`] carry.
    token: usize,
    /// It last said a window above this process's integrity level is in
    /// front.
    raised: bool,
    /// Such a window may be in front already, which it is yet to say.
    ahead: helper::Ahead,
    /// It was asked to hand on the input. It may have stopped by itself
    /// since: asked again each second (see [`helper::relay_post`]).
    relay: Relay,
    /// The keys it was last asked for as the cursor is on the server (see
    /// [`helper::COMBOS`]).
    combos: u64,
    /// [`POLL_TIMER`] runs.
    polling: bool,
    /// What [`POLL_TIMER`] saw of the cursor.
    looks: helper::Looks,
    /// Events handed on and let through (see [`helper::Passed`]).
    passed: helper::Passed,
    /// While an event handed on is worked out: the answer so far, where
    /// [`put_cursor`] notes where the helper is to put the cursor.
    answer: Option<Answer>,
}

impl Link {
    fn new() -> Link {
        Link {
            agent: null_mut(),
            answered: false,
            token: 0,
            raised: false,
            ahead: helper::Ahead::default(),
            relay: Relay::Nothing,
            combos: 0,
            polling: false,
            looks: helper::Looks::default(),
            passed: helper::Passed::default(),
            answer: None,
        }
    }

    fn linked(&self) -> bool {
        !self.agent.is_null() && self.answered
    }

    /// Whether a window above this process's integrity level is in front, or
    /// may be ([`helper::Ahead`]).
    fn may_be_raised(&self) -> bool {
        self.raised || self.ahead.lasts(Instant::now())
    }
}

/// Looks for the input helper's window if none is known, says hello
/// to it until it answers, and forgets it once it is gone.
fn look_for_helper() {
    let window = WINDOW.with(|w| w.get());
    if window.is_null() {
        return;
    }
    let mut lines = Vec::new();
    LINK.with(|l| {
        let mut l = l.borrow_mut();
        if !l.agent.is_null() && unsafe { IsWindow(l.agent) } == 0 {
            lines.push("the input helper's window is gone".to_string());
            *l = Link::new();
        }
        if l.agent.is_null() {
            let class = wide(helper::AGENT_CLASS);
            let found = unsafe { FindWindowExW(HWND_MESSAGE, null_mut(), class.as_ptr(), null()) };
            if found.is_null() {
                return;
            }
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(found, &mut pid) };
            lines.push(format!("found the input helper's window (process {pid})"));
            l.agent = found;
        }
        if !l.answered {
            unsafe { PostMessageW(l.agent, helper::HELLO, window as WPARAM, 0) };
        }
    });
    lines.into_iter().for_each(say);
}

/// Asks the helper to hand on the input or not, and looks for the cursor at
/// a client's border or not, as [`helper::relay_wanted`] and
/// [`helper::polls`] say for `remote` and `held` (whether the keys to cross
/// with are held, asked only when it matters). `again`: asks for the input
/// once more (see [`helper::relay_post`]).
fn follow_helper(remote: bool, held: impl FnOnce() -> bool, again: bool) {
    let window = WINDOW.with(|w| w.get());
    if window.is_null() {
        return;
    }
    let mut lines = Vec::new();
    let (linked, raised) = LINK.with(|l| (l.borrow().linked(), l.borrow().may_be_raised()));
    // Not with LINK borrowed: `held` looks at it too ([`key_state`]).
    let relay = helper::relay_wanted(linked, raised, remote, held);
    LINK.with(|l| {
        let mut l = l.borrow_mut();
        if let Some(on) = helper::relay_post(relay, l.relay, again)
            && !l.agent.is_null()
        {
            unsafe { PostMessageW(l.agent, helper::RELAY, l.token, on as LPARAM) };
        }
        let combos = crossing::CROSSING.load(Ordering::Relaxed);
        if linked && (combos != l.combos || (again && combos != 0)) {
            l.combos = combos;
            unsafe { PostMessageW(l.agent, helper::COMBOS, l.token, combos as LPARAM) };
        }
        if relay != l.relay {
            let was_all = l.relay == Relay::All;
            l.relay = relay;
            if was_all || relay == Relay::All {
                lines.push(if relay == Relay::All && !l.raised {
                "the input helper is asked for the input while the cursor is on the client: the mouse hook did not see it go over".to_string()
            } else if relay == Relay::All {
                "a window above this process's integrity level is in front: the input helper hands on the input while the cursor is on the client".to_string()
            } else {
                "the input helper no longer hands on the input".to_string()
            });
            }
        }
        let poll = helper::polls(linked, raised, remote);
        if poll != l.polling {
            l.polling = poll;
            l.looks.begin(None, tick(), last_input());
            unsafe {
                if poll {
                    SetTimer(window, POLL_TIMER, POLL_EVERY_MS, None);
                } else {
                    KillTimer(window, POLL_TIMER);
                }
            }
        }
    });
    lines.into_iter().for_each(say);
}

/// Stops the helper handing on the input, as the capture ends.
fn let_go_of_helper() {
    let window = WINDOW.with(|w| w.get());
    LINK.with(|l| {
        let mut l = l.borrow_mut();
        if l.relay != Relay::Nothing && !l.agent.is_null() {
            unsafe { PostMessageW(l.agent, helper::RELAY, l.token, 0) };
        }
        if l.combos != 0 && !l.agent.is_null() {
            unsafe { PostMessageW(l.agent, helper::COMBOS, l.token, 0) };
        }
        if l.polling && !window.is_null() {
            unsafe { KillTimer(window, POLL_TIMER) };
        }
        *l = Link::new();
    });
}

/// Puts the server's cursor at (x, y). While an event the helper handed on
/// is worked out, the helper does it as its hook returns. While a window
/// above this process's integrity level is in front, where `SetCursorPos`
/// fails, or when it failed, the helper is asked to.
fn put_cursor(x: i32, y: i32) {
    let (answering, through_helper) = LINK.with(|l| {
        let mut l = l.borrow_mut();
        if let Some(a) = l.answer.as_mut() {
            a.warp = Some((x, y));
            return (true, false);
        }
        (false, l.linked() && l.raised)
    });
    if answering {
        return;
    }
    if !through_helper && unsafe { SetCursorPos(x, y) } != 0 {
        return;
    }
    LINK.with(|l| {
        let l = l.borrow();
        if l.linked() {
            unsafe { PostMessageW(l.agent, helper::WARP, l.token, helper::pack_xy(x, y)) };
        }
    });
}

/// Works out an event the helper handed on with `f` (the hooks' own code):
/// what to answer it.
fn answer_handed_on(ev: helper::Event, f: impl FnOnce() -> Option<bool>) -> LRESULT {
    LINK.with(|l| l.borrow_mut().answer = Some(Answer::default()));
    let swallow = f().unwrap_or(false);
    LINK.with(|l| {
        let mut l = l.borrow_mut();
        let mut a = l.answer.take().unwrap_or_default();
        a.swallow = swallow;
        if !swallow {
            l.passed.note(ev, Instant::now());
        }
        a.to_lresult()
    })
}

/// Whether the server's own hook sees `ev` after the helper handed it on
/// and it was let through: skipped then.
fn handed_on_already(ev: helper::Event) -> bool {
    LINK.with(|l| l.borrow_mut().passed.take(ev, Instant::now()))
}

#[derive(Default)]
struct Stats {
    hook_moves: u64,
    raw: u64,
    motions_logged: u64,
    errors_logged: u64,
    behind_logged: u64,
    dropped_logged: u64,
}

struct Ctx {
    /// The clients next to the server.
    roots: Vec<Root>,
    /// Monitor list for `server_monitor`, with the virtual screen it was read for.
    monitors: (Rect, Vec<Rect>),
    engine: Engine,
    motion: MotionOut,
    events: mpsc::Sender<Event>,
    out: Vec<Out>,
    /// Where the local cursor is held while remote.
    anchor: Anchor,
    stats: Stats,
    /// Whether it was said that the mouse hook sees nothing ([`tell_loss`]).
    loss_told: bool,
    /// Last position of an absolute pointing device (remote desktop, tablet),
    /// to turn its positions into moves.
    last_abs: Option<(i32, i32)>,
    /// Where the server's cursor was at the last hooked move while remote.
    last_pt: Option<(i32, i32)>,
    /// Where the server's cursor was held as it came back outside the mouse
    /// hook, and where it was put then, until the next mouse event (see
    /// [`worked_out_before`]).
    back_from: Option<((i32, i32), (i32, i32))>,
    /// The looks of [`UNHELD_TIMER`] so far, and the moves the hook had seen
    /// at the last one.
    unheld_looks: u32,
    unheld_moves: u64,
    /// Since when the cursor went over to a client and is not on the anchor
    /// yet. The first move after the veil has blanked it (see
    /// [`veil_proc`]) puts it there: put there at once, it was seen in the
    /// middle of the monitor for some milliseconds, still an arrow, until
    /// the veil got `WM_SETCURSOR`. Moves meanwhile are measured from where
    /// it went over.
    hold_pending: Option<Instant>,
    /// When the cursor last came back ([`tick`]).
    back: Option<u32>,
    /// Drops here the files of a drag from a client, if this server can.
    sink: SinkSlot,
    /// Calls for the sink, handed on at [`WM_SINK`] in the order queued.
    sink_out: Vec<SinkCall>,
    /// Where the mouse hook last saw the server's cursor while local, or
    /// the cursor was put on leaving a client (see [`Ctx::check_unseen`]).
    local_pt: Option<(i32, i32)>,
    /// Whether the input is on another desktop (see [`follow_desktop`]).
    desktop: Desktop,
    /// The name of this thread's desktop.
    own_desktop: String,
}

/// A call for the server sink, queued by the hooks.
enum SinkCall {
    /// `Out::SinkStart`.
    Start {
        id: u64,
        names: Vec<String>,
        buttons: u32,
    },
    /// `Out::SinkUp`.
    Up(u8),
    /// The cursor went over to a client.
    Leave,
    /// Escape went down on the server.
    Escape,
    /// The capture stopped.
    Stop,
}

/// Queues `call` for the sink and asks the message loop to hand it on.
fn queue_sink(sink_out: &mut Vec<SinkCall>, call: SinkCall) {
    sink_out.push(call);
    unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_SINK, 0, 0) };
}

impl Ctx {
    /// Carries out queued outputs. Returns where to put the local cursor, if anywhere;
    /// the caller does that after releasing the state.
    fn flush(&mut self) -> Option<(i32, i32)> {
        let mut warp = None;
        for out in self.out.drain(..) {
            match out {
                Out::Send(msg) => {
                    self.motion.put(msg, &self.events);
                }
                Out::Motion(x, y, frac) => self.motion.send(x, y, frac),
                Out::Target(id) => {
                    let _ = self.events.send(Event::Target(id));
                    self.motion.select(id);
                }
                Out::Entered { client, server } => {
                    let enter = Msg::Enter {
                        x: client.0,
                        y: client.1,
                    };
                    self.motion.put(enter, &self.events);
                    let at = monitor_at(server).map_or(server, pointer::center);
                    // Not `Ctx::log`: `self.out` is borrowed.
                    log!(
                        "enter: server ({}, {}) -> client ({}, {}), cursor held at ({}, {})",
                        server.0,
                        server.1,
                        client.0,
                        client.1,
                        at.0,
                        at.1
                    );
                    self.back_from = None;
                    self.anchor.hold(at);
                    let pct = monitor_scale_pct(at);
                    self.engine.set_source_scale_pct(pct);
                    if let Some(m) = monitor_at(at) {
                        self.engine.set_source_size(
                            (m.right - m.left).max(0) as u32,
                            (m.bottom - m.top).max(0) as u32,
                        );
                    }
                    // The veil goes up and the cursor goes blank here in the
                    // hook, on the thread the veil belongs to: shown later
                    // from the message loop, the cursor was seen in the
                    // middle of the monitor for a moment on its way to the
                    // client. The blank takes only once the veil gets
                    // `WM_SETCURSOR`; the next move puts the cursor on the
                    // anchor.
                    let veil = monitor_at(server).unwrap_or_else(virtual_screen);
                    VEIL_AT.with(|v| v.set(veil));
                    show_veil(veil);
                    unsafe { SetCursor(null_mut()) };
                    if VEIL.with(|v| v.get()).is_null() {
                        self.hold_pending = None;
                        self.last_pt = Some(at);
                        warp = Some(at);
                    } else {
                        let mut p = POINT { x: 0, y: 0 };
                        let here = if unsafe { GetCursorPos(&mut p) } != 0 {
                            (p.x, p.y)
                        } else {
                            server
                        };
                        self.last_pt = Some(here);
                        self.hold_pending = Some(Instant::now());
                    }
                    unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_VEIL, 1, 0) };
                    // A file drag came along: its button is let go here
                    // once the cursor is under the veil.
                    let carried = self.engine.drag_buttons();
                    CARRIED.set(CARRIED.get().over(carried));
                    if CARRIED.get().to_put_in(true) != 0 {
                        unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_DRAG_UP, 0, 0) };
                    }
                    // Not from inside a hook callback: the message loop does it.
                    unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_REHOOK, 0, 0) };
                    // A drop the sink still holds would land on the server
                    // wherever the cursor is when its files come.
                    queue_sink(&mut self.sink_out, SinkCall::Leave);
                    if self.engine.take_lone_modifier() {
                        unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_LONE_MODIFIER, 0, 0) };
                    }
                }
                Out::Left { reason, warp: to } => {
                    self.back = Some(tick());
                    self.back_from = self.last_pt.take().map(|from| (from, to));
                    self.hold_pending = None;
                    unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_VEIL, 0, 0) };
                    self.motion.put(Msg::Leave, &self.events);
                    log!("leave ({reason:?}): server cursor at ({}, {})", to.0, to.1);
                    self.anchor.release();
                    self.local_pt = Some(to);
                    warp = Some(to);
                }
                // From the message loop: the hook puts the cursor at the
                // border first, where the sink's drag has to begin.
                Out::SinkStart { id, names, buttons } => {
                    queue_sink(&mut self.sink_out, SinkCall::Start { id, names, buttons });
                }
                Out::SinkUp(button) => queue_sink(&mut self.sink_out, SinkCall::Up(button)),
            }
        }
        self.follow_helper(false);
        warp
    }

    /// [`follow_helper`] as the engine has the cursor and the keys now.
    fn follow_helper(&mut self, again: bool) {
        let engine = &mut self.engine;
        follow_helper(engine.is_remote(), || engine.holds_to_cross(), again);
    }

    /// With a window above this process's integrity level in front, where
    /// the hooks see nothing: the cursor taken where Windows put it, as a
    /// hooked move would be, so it goes over at a client's border. As with the
    /// hooks, not one a program put there. Returns where to put the cursor, as
    /// [`Ctx::flush`].
    ///
    /// Before the helper said that there is such a window, only a cursor the
    /// hook did not see get there.
    fn poll_border(&mut self) -> Option<(i32, i32)> {
        if self.engine.is_remote() {
            return None;
        }
        let (said, may_be) = LINK.with(|l| (l.borrow().raised, l.borrow().may_be_raised()));
        if !may_be {
            // The looks end.
            self.follow_helper(false);
            return None;
        }
        // Before the place: what moves it from here on is for the next look.
        let now = tick();
        let at = cursor_pos()?;
        let moved = LINK.with(|l| {
            l.borrow_mut()
                .looks
                .see(at, now, last_input(), KEY_AT.get())
        });
        if !moved || (!said && self.local_pt.map(on_monitor) == Some(at)) {
            return None;
        }
        self.got_to(at)
    }

    /// The helper says that the cursor got to `at`, an edge, at `sent`
    /// ([`helper::EDGE`] with `token`): [`Ctx::poll_border`], without waiting
    /// for the next look.
    fn touched(&mut self, token: usize, at: (i32, i32), sent: u32) -> Option<(i32, i32)> {
        let ours = LINK.with(|l| {
            let l = l.borrow();
            l.linked() && l.raised && helper::from_server(l.token, token)
        });
        if !ours || self.engine.is_remote() || helper::before_back(sent, self.back) {
            return None;
        }
        let at = on_monitor(at);
        LINK.with(|l| l.borrow_mut().looks.begin(Some(at), tick(), last_input()));
        let warp = self.got_to(at);
        if self.engine.is_remote() && warp.is_none() {
            let now = cursor_pos();
            let there = now
                .is_some_and(|now| monitor_at(now).is_some_and(|area| helper::at_edge(now, area)));
            self.last_pt = Some(helper::measured_from(at, now, there));
        }
        warp
    }

    /// The user moved the cursor to `at` on the server, unseen by the hook.
    fn got_to(&mut self, at: (i32, i32)) -> Option<(i32, i32)> {
        self.local_pt = Some(at);
        let hits = probe(&self.roots, POINT { x: at.0, y: at.1 }, &mut self.monitors);
        self.end_unseen_drop(!hits.is_empty());
        self.engine.on_local_move(&hits, &mut self.out);
        if self.engine.is_remote() {
            let said = LINK.with(|l| {
                let mut l = l.borrow_mut();
                if !l.raised {
                    // The helper is asked for the input now, and may be late.
                    l.ahead.begin(Instant::now());
                }
                l.raised
            });
            self.log(format!(
                "enter: seen at ({}, {}) with a window above this process's integrity level in front{}",
                at.0,
                at.1,
                if said { "" } else { ", before the input helper said so" }
            ));
        }
        self.flush()
    }

    /// Lets a file drag that rests on an edge go over once it is reported
    /// (see [`Engine::files_told`]), the cursor still being there. From the
    /// message loop: the hooks took each button before it. Returns where to
    /// put the cursor, as [`Ctx::flush`].
    fn files_told(&mut self) -> Option<(i32, i32)> {
        if self.engine.files_told(&mut self.out)
            && let Some((x, y)) = cursor_pos()
        {
            let hits = probe(&self.roots, POINT { x, y }, &mut self.monitors);
            self.engine.on_local_move(&hits, &mut self.out);
        }
        self.flush()
    }

    /// At a client's border: a file drag that came over from a client and is
    /// over, its button having gone up unseen by the hook, does not go on
    /// with the cursor.
    fn end_unseen_drop(&mut self, at_border: bool) {
        let held = self.engine.sink_held();
        if !at_border || held == 0 {
            return;
        }
        let starts = (self.sink_out.iter()).any(|c| matches!(c, SinkCall::Start { .. }));
        let (down, over) =
            (crate::lock(&self.sink).as_ref()).map_or((0, false), |s| (s.put_down(), s.is_over()));
        if !starts && drop_unseen(held, down, over, button_state) {
            self.log(
                "file drag from a client: its button went up unseen: it does not go on".into(),
            );
            self.engine.sink_went_up(&mut self.out);
        }
    }

    /// Gives the cursor back to the server, left at `at`, if it went there
    /// without the hook seeing it and cannot be held; whether it did.
    ///
    /// Measured, on Windows 11: with a window above this process's integrity
    /// level in front and no helper, the hook gets no moves, yet gets the
    /// clicks on the windows below that level. The user saw the server's
    /// cursor move, and what they clicked with it was clicked on the client.
    fn let_go_unheld(&mut self, at: (i32, i32)) -> bool {
        if !MOVES_FROM_HOOK
            || !self.engine.is_remote()
            || !moved_unseen(at, self.last_pt)
            || LINK.with(|l| l.borrow().linked())
            || can_hold(at)
        {
            return false;
        }
        self.log(
            "a window above this process's integrity level is in front and no input helper runs: \
             the mouse moves the server's cursor, so it is given back to the server"
                .into(),
        );
        self.engine.let_go_at(at, &mut self.out);
        true
    }

    fn on_mouse(&mut self, msg: u32, info: &MSLLHOOKSTRUCT, hooked: bool) -> bool {
        if msg != WM_MOUSEMOVE {
            // Then it is a click here, as any while the cursor is local.
            self.let_go_unheld((info.pt.x, info.pt.y));
        }
        let back_from = self.back_from.take().filter(|_| hooked);
        let out = &mut self.out;
        let wheel = ((info.mouseData >> 16) as u16 as i16) as i32;
        match msg {
            WM_MOUSEMOVE => {
                if self.engine.is_remote() {
                    self.stats.hook_moves += 1;
                    if !MOVES_FROM_HOOK {
                        // Swallowed so the cursor stays on the anchor; the
                        // move comes from Raw Input, read here at the pace of
                        // the mouse since Windows posts WM_INPUT to a window
                        // in the background only about 125 times a second.
                        for raw in drain_raw_buffer() {
                            self.on_raw(raw);
                        }
                        return true;
                    }
                    // Windows moves the server's cursor as it always does;
                    // the move is the difference from the last position.
                    // Not swallowing it keeps Windows' sub-pixel remainder,
                    // which a cursor held in place loses.
                    let pt = (info.pt.x, info.pt.y);
                    let mut from = measure_from(pt, self.last_pt, self.anchor.held());
                    if hooked && jumps(pt, from) {
                        from = put_since(from, cursor_pos());
                    }
                    self.last_pt = Some(pt);
                    let (dx, dy) = (pt.0 - from.0, pt.1 - from.1);
                    if dx != 0 || dy != 0 {
                        self.engine.on_raw_motion(dx, dy, out);
                    }
                    if !self.engine.is_remote() {
                        // Back on the server: the warp after this puts the
                        // cursor at the edge; Windows must not move it on.
                        return true;
                    }
                    if let Some(since) = self.hold_pending {
                        if since.elapsed() < BLANK_WAIT {
                            // Not blank yet: it stays off the anchor.
                            self.last_pt = Some(on_monitor(pt));
                            return false;
                        }
                        // No `WM_SETCURSOR` came (another window holds the
                        // mouse capture, say): put on the anchor as before,
                        // or the cursor stays held at the edge.
                        self.hold_pending = None;
                        if let Some((ax, ay)) = self.anchor.held() {
                            put_cursor(ax, ay);
                            self.last_pt = Some((ax, ay));
                            if proto::status::verbose() {
                                self.log(format!(
                                    "enter: the veil did not blank the cursor within {} ms; put on the anchor from the hook",
                                    BLANK_WAIT.as_millis()
                                ));
                            }
                            return true;
                        }
                    }
                    if let Some(at) = self.anchor.held()
                        && far_from(pt, at)
                    {
                        let (ax, ay) = at;
                        // Put back here, inside the hook, with this move
                        // swallowed: Windows works out the next move only
                        // after the hook returns, so it starts from the
                        // anchor and no move is measured from the wrong place.
                        put_cursor(ax, ay);
                        self.last_pt = Some((ax, ay));
                        return true;
                    }
                    return false;
                }
                let pt = (info.pt.x, info.pt.y);
                if let Some((from, to)) = back_from
                    && helper::before_back(info.time, self.back.map(|b| b.wrapping_add(TICK)))
                    && let Some((x, y)) = worked_out_before(pt, from, to)
                {
                    self.log(format!(
                        "a move from before the cursor came back, to ({}, {}): made from the edge, to ({x}, {y})",
                        pt.0, pt.1
                    ));
                    put_cursor(x, y);
                    self.local_pt = Some((x, y));
                    return true;
                }
                self.local_pt = Some(pt);
                self.engine.on_drag_near(|| {
                    monitor_at(pt).map_or([false; 4], |area| dnd::source::near_edges(pt, area))
                });
                let hits = probe(&self.roots, info.pt, &mut self.monitors);
                self.end_unseen_drop(!hits.is_empty());
                self.engine.on_local_move(&hits, &mut self.out)
            }
            WM_LBUTTONDOWN => self.engine.on_button(BUTTON_LEFT, true, out),
            WM_LBUTTONUP => self.engine.on_button(BUTTON_LEFT, false, out),
            WM_RBUTTONDOWN => self.engine.on_button(BUTTON_RIGHT, true, out),
            WM_RBUTTONUP => self.engine.on_button(BUTTON_RIGHT, false, out),
            WM_MBUTTONDOWN => self.engine.on_button(BUTTON_MIDDLE, true, out),
            WM_MBUTTONUP => self.engine.on_button(BUTTON_MIDDLE, false, out),
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let button = match info.mouseData >> 16 {
                    1 => BUTTON_BACK,
                    2 => BUTTON_FORWARD,
                    _ => 0,
                };
                self.engine.on_button(button, msg == WM_XBUTTONDOWN, out)
            }
            WM_MOUSEWHEEL => self.engine.on_wheel(0, wheel, out),
            WM_MOUSEHWHEEL => self.engine.on_wheel(wheel, 0, out),
            _ => self.engine.is_remote(),
        }
    }

    fn on_raw(&mut self, raw: RawMove) {
        if !self.engine.is_remote() {
            self.last_abs = None;
            return;
        }
        let (dx, dy) = match raw {
            RawMove::Relative(dx, dy) => (dx, dy),
            RawMove::Absolute { x, y, virtual_desk } => {
                let area = if virtual_desk {
                    virtual_screen()
                } else {
                    monitor_at((0, 0)).unwrap_or_else(virtual_screen)
                };
                let px = area.left + (i64::from(x) * i64::from(area.width()) / 65_535) as i32;
                let py = area.top + (i64::from(y) * i64::from(area.height()) / 65_535) as i32;
                match self.last_abs.replace((px, py)) {
                    Some((lx, ly)) => (px - lx, py - ly),
                    None => return,
                }
            }
        };
        if dx == 0 && dy == 0 {
            return;
        }
        self.stats.raw += 1;
        self.engine.on_raw_motion(dx, dy, &mut self.out);
    }

    /// Puts the cursor back on the anchor if something else moved it, since
    /// moves are measured from there.
    fn keep_anchor(&mut self) {
        let Some((x, y)) = self.anchor.held() else {
            return;
        };
        let mut p = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut p) } == 0 {
            return;
        }
        // With moves from the hook the hook itself puts the cursor back: done
        // from here, a move Windows had already worked out would be measured
        // from the wrong place.
        if !MOVES_FROM_HOOK && (p.x, p.y) != (x, y) {
            self.recenter();
        }
    }

    /// Puts the server's cursor back on the anchor; moves are measured from there.
    fn recenter(&mut self) {
        if let Some((x, y)) = self.anchor.held() {
            put_cursor(x, y);
            self.last_pt = Some((x, y));
        }
    }

    /// The veil blanked the cursor: the next move puts it on the anchor. The
    /// hook does that, not the veil: Windows may have worked a move out from
    /// where the cursor was that the hook has yet to see, and nothing would
    /// tell it from one worked out from the anchor.
    fn on_blank(&mut self) {
        let Some(since) = self.hold_pending.take() else {
            return;
        };
        if self.engine.is_remote() && proto::status::verbose() {
            let client = self
                .engine
                .virtual_cursor()
                .map(|(x, y)| format!(", client cursor ({x}, {y})"))
                .unwrap_or_default();
            self.log(format!(
                "enter: cursor blank after {:.1} ms{client}",
                since.elapsed().as_secs_f64() * 1000.0
            ));
        }
    }

    /// Sets [`proto::status::Status::set_cross_unseen`]: the cursor is local
    /// where a move would take it over to a client, yet the mouse hook did
    /// not see it get there. Measured: while a window of a process above
    /// this one's integrity level is in front, Windows calls neither the
    /// hook nor Raw Input, wherever the cursor is, and `SetCursorPos` fails;
    /// `GetCursorPos` still tells where it is. Logs each change.
    fn check_unseen(&mut self) {
        let at = cursor_pos();
        let unseen = match at {
            Some((x, y)) if !self.engine.is_remote() && self.local_pt.map(on_monitor) != at => {
                let hits = probe(&self.roots, POINT { x, y }, &mut self.monitors);
                self.engine.would_enter(&hits)
            }
            _ => false,
        };
        let status = self.motion.status();
        if unseen == status.cross_unseen() {
            return;
        }
        status.set_cross_unseen(unseen);
        let (x, y) = at.unwrap_or_default();
        self.log(if unseen {
            format!(
                "the cursor is at ({x}, {y}), a client's border, but the mouse hook did not see it \
                 get there: Windows keeps the mouse from it while a window above this \
                 process's integrity level is in front"
            )
        } else {
            "the cursor left the client's border, or the mouse hook sees it again".into()
        });
    }

    /// Whether the mouse hook stopped seeing moves while remote: none came in
    /// the last second, yet the cursor is no longer where the last one left
    /// it. Not while the user does not move the mouse, when it stays there.
    fn mouse_hook_lost(&self) -> bool {
        if !MOVES_FROM_HOOK || !self.engine.is_remote() || self.stats.hook_moves > 0 {
            return false;
        }
        let Some(last) = self.last_pt else {
            return false;
        };
        let mut p = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut p) } == 0 {
            return false;
        }
        (p.x, p.y) != last
    }

    /// At most one line per second, only while something happens and only when
    /// verbose logging is on.
    fn log_stats(&mut self) {
        let motions = self.motion.sent() - self.stats.motions_logged;
        let errors = self.motion.send_errors() - self.stats.errors_logged;
        let moves = self.stats.hook_moves;
        let raw = self.stats.raw;
        let behind = self.motion.behind() - self.stats.behind_logged;
        let dropped = self.motion.dropped() - self.stats.dropped_logged;
        self.stats = Stats {
            hook_moves: 0,
            raw: 0,
            motions_logged: self.motion.sent(),
            errors_logged: self.motion.send_errors(),
            behind_logged: self.motion.behind(),
            dropped_logged: self.motion.dropped(),
        };
        if (motions == 0 && moves == 0 && errors == 0) || !proto::status::verbose() {
            return;
        }
        let at = self
            .engine
            .virtual_cursor()
            .map(|(x, y)| format!(", client cursor ({x}, {y})"))
            .unwrap_or_default();
        self.log(format!(
            "current rate {motions} Hz (raw {raw}/s, hook moves {moves}/s, send errors {errors}, \
             positions that waited behind another {behind}, dropped {dropped}){at}"
        ));
    }

    /// Logs a line.
    fn log(&self, line: String) {
        log!("{line}");
    }
}

/// When the user last moved the mouse or pressed anything, on [`tick`]'s
/// clock, whatever window is in front. Not changed by `SetCursorPos`.
fn last_input() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: a plain call; `info` is of the size it says.
    (unsafe { GetLastInputInfo(&mut info) } != 0).then_some(info.dwTime)
}

/// The milliseconds of the clock that dates messages (`GetMessageTime`).
fn tick() -> u32 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTickCount() -> u32;
    }
    // SAFETY: a plain call.
    unsafe { GetTickCount() }
}

/// Where the server's cursor is, if Windows tells.
fn cursor_pos() -> Option<(i32, i32)> {
    let mut p = POINT { x: 0, y: 0 };
    (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
}

/// Where Windows puts the cursor for a hooked move to `pt`: on the nearest
/// monitor. The hook sees a move past the border before it is held there.
fn on_monitor(pt: (i32, i32)) -> (i32, i32) {
    monitor_at(pt).map_or(pt, |m| m.clamp(pt.0, pt.1))
}

/// Whether the cursor at `at` is not where the last move the hook saw,
/// `last`, left it.
fn moved_unseen(at: (i32, i32), last: Option<(i32, i32)>) -> bool {
    last.is_some_and(|last| at != last && at != on_monitor(last))
}

/// Whether Windows lets this process put the cursor, now at `at`, anywhere:
/// not while a window above its integrity level is in front.
fn can_hold(at: (i32, i32)) -> bool {
    // SAFETY: a plain call.
    unsafe { SetCursorPos(at.0, at.1) != 0 }
}

/// Whether `pt` is far enough from the anchor `at` to put the cursor back.
fn far_from(pt: (i32, i32), at: (i32, i32)) -> bool {
    (pt.0 - at.0).abs() > RECENTER_AT || (pt.1 - at.1).abs() > RECENTER_AT
}

/// Whether the mouse hardly goes from `from` to `pt` in one move, so that it
/// is looked whether a program put the cursor elsewhere in between.
fn jumps(pt: (i32, i32), from: (i32, i32)) -> bool {
    (pt.0 - from.0).abs() >= JUMP || (pt.1 - from.1).abs() >= JUMP
}

/// Where a hooked move is measured from that would be from `from`, with the
/// cursor at `now` as the hook runs, before the move: a program here put the
/// cursor there since, which moved no mouse. Measured from `from`, its way
/// there took the cursor off the client's screen.
fn put_since(from: (i32, i32), now: Option<(i32, i32)>) -> (i32, i32) {
    now.filter(|&at| moved_unseen(at, Some(from)))
        .unwrap_or(from)
}

/// Where a hooked move to `pt` while remote is measured from: the last
/// hooked position, else the anchor.
fn measure_from(
    pt: (i32, i32),
    last: Option<(i32, i32)>,
    anchor: Option<(i32, i32)>,
) -> (i32, i32) {
    last.or(anchor).unwrap_or(pt)
}

/// Where the move to `pt`, the first since the cursor came back to the
/// server, belongs if Windows worked it out before, from `from`, where the
/// cursor was held, and not from `to`, where it was put. A file drag brings
/// the cursor back from the message loop, with such a move maybe on its way
/// to the hook: let through, it took the cursor back to the middle of the
/// monitor, and the files were dropped there.
fn worked_out_before(pt: (i32, i32), from: (i32, i32), to: (i32, i32)) -> Option<(i32, i32)> {
    let far = |a: (i32, i32)| (pt.0 - a.0).abs().max((pt.1 - a.1).abs());
    (far(from) < far(to)).then(|| (to.0 + pt.0 - from.0, to.1 + pt.1 - from.1))
}

/// Display scale in percent of the monitor (x, y) is on (100 at 96 DPI).
fn monitor_scale_pct((x, y): (i32, i32)) -> u16 {
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let (mut dx, mut dy) = (96u32, 96u32);
    if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) } != 0 {
        return 100;
    }
    (dx * 100 / 96) as u16
}

fn rect(r: RECT) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn virtual_screen() -> Rect {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        Rect {
            left,
            top,
            right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

fn monitor_info(m: HMONITOR) -> Option<MONITORINFO> {
    let mut mi: MONITORINFO = unsafe { zeroed() };
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    (unsafe { GetMonitorInfoW(m, &mut mi) } != 0).then_some(mi)
}

/// The monitor (x, y) is on, or the nearest one.
fn monitor_at((x, y): (i32, i32)) -> Option<Rect> {
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    monitor_info(monitor).map(|mi| rect(mi.rcMonitor))
}

/// The clients the cursor at `pt` may enter there (see [`layout::probe`]). The
/// list in `monitors` is read again when the virtual screen changes.
fn probe(roots: &[Root], pt: POINT, monitors: &mut (Rect, Vec<Rect>)) -> Vec<Entry> {
    let desk = virtual_screen();
    if roots.iter().any(|r| r.server_monitor.is_some()) && monitors.0 != desk {
        *monitors = (desk, list_monitors().into_iter().map(|(r, _)| r).collect());
    }
    layout::probe(roots, (pt.x, pt.y), desk, &monitors.1, || {
        let monitor = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
        monitor_info(monitor).map(|mi| rect(mi.rcMonitor))
    })
}

unsafe extern "system" fn collect_monitor(
    m: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> windows_sys::core::BOOL {
    let list = unsafe { &mut *(data as *mut Vec<(Rect, bool)>) };
    if let Some(mi) = monitor_info(m) {
        list.push((rect(mi.rcMonitor), mi.dwFlags & MONITORINFOF_PRIMARY != 0));
    }
    1
}

/// Monitors in `EnumDisplayMonitors` order (the numbers `server_monitor` uses),
/// each with whether it is the primary one.
fn list_monitors() -> Vec<(Rect, bool)> {
    let mut list: Vec<(Rect, bool)> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect_monitor),
            &mut list as *mut _ as LPARAM,
        );
    }
    list
}

fn log_screens(plan: &Plan) {
    let list = list_monitors();
    for (i, (r, primary)) in list.iter().enumerate() {
        log!(
            "monitor {i}: ({}, {})-({}, {}) {}x{}{}",
            r.left,
            r.top,
            r.right,
            r.bottom,
            r.width(),
            r.height(),
            if *primary { " primary" } else { "" }
        );
    }
    let d = virtual_screen();
    log!(
        "virtual screen: ({}, {})-({}, {})",
        d.left,
        d.top,
        d.right,
        d.bottom
    );
    for root in plan.roots() {
        let placement = &plan.placements()[root.slot];
        let name = placement.label();
        let side = root.side;
        // The far side of a split client is entered only once its monitors
        // are known and can be cut there.
        let when = if side == placement.side {
            ""
        } else {
            " if its monitors can be split"
        };
        match root.server_monitor {
            None => {
                log!("client {name}: entering on the {side} border of the virtual screen{when}")
            }
            Some(n) if n < list.len() => {
                log!("client {name}: entering on the {side} border of monitor {n}{when}")
            }
            Some(n) => log!(
                "client {name}: monitor {n} does not exist (there are {}), it cannot be entered",
                list.len()
            ),
        }
    }
}

/// Whether this session is locked or not the active one (see
/// [`session_lock::windows_held`]); `None` when Windows does not tell.
fn session_held() -> Option<bool> {
    let mut buf: *mut u16 = null_mut();
    let mut len = 0u32;
    // SAFETY: Windows allocates the buffer, read as the structure it holds
    // when long enough, and freed here.
    unsafe {
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buf,
            &mut len,
        ) == 0
            || buf.is_null()
        {
            return None;
        }
        let held = (len as usize >= size_of::<WTSINFOEXW>()).then(|| {
            let info = &*(buf as *const WTSINFOEXW);
            let l1 = info.Data.WTSInfoExLevel1;
            (info.Level == 1).then(|| session_lock::windows_held(l1.SessionState, l1.SessionFlags))
        });
        WTSFreeMemory(buf.cast());
        held.flatten()
    }
}

/// Whether this session is used from another computer (see
/// [`proto::remote`]): `SM_REMOTESESSION`, or a client protocol other than
/// the console's.
fn remote_session() -> bool {
    // SAFETY: a plain call.
    let metric = unsafe { GetSystemMetrics(SM_REMOTESESSION) };
    let mut buf: *mut u16 = null_mut();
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

/// Looks at whether this session is locked, not the active one, or used
/// from another computer, and sets [`session_lock`] for it. Returns true
/// once it just came to be, when the cursor has to be brought back to the
/// server.
fn look_at_session() -> bool {
    session_lock::look(|| (session_held(), remote_session()))
}

/// [`look_at_session`], then brings the cursor back when it says so. On
/// the capture thread, only when there is no session thread.
fn follow_session() {
    if look_at_session() {
        bring_back_cursor();
    }
}

/// Brings the cursor back to the server while the session holds it. On the
/// capture thread.
fn bring_back_cursor() {
    warp(
        with_ctx(|c| {
            c.engine.check_lock(&mut c.out);
            c.flush()
        })
        .flatten(),
    );
}

/// Looks at the session at each notification (`wake`) and every
/// [`SESSION_EVERY`] until the sender of `wake` is dropped, and posts
/// [`WM_SESSION`] to the capture thread `capture` when the cursor has to
/// come back. Not on the capture thread: it runs the hooks, and every mouse
/// move and key of the desktop would wait for the Terminal Services calls.
/// The capture thread sets [`session_lock`] as well, when it is told of a
/// lock: a look begun before that does not undo it.
fn watch_session(capture: u32, wake: mpsc::Receiver<()>) {
    session_lock::look_when_woken(&wake, SESSION_EVERY, || {
        if look_at_session() {
            // SAFETY: plain call; the thread may have ended, then it fails.
            unsafe { PostThreadMessageW(capture, WM_SESSION, 0, 0) };
        }
    });
}

/// The session changed, as the notification `event` tells. A lock brings the
/// cursor back at once: a look may take long, and what is typed meanwhile
/// would go to the client. On the capture thread.
fn session_changed(event: u32) {
    let lock = match event {
        WTS_SESSION_LOCK => Some(true),
        WTS_SESSION_UNLOCK => Some(false),
        _ => None,
    };
    if lock.is_some_and(session_lock::notice) {
        bring_back_cursor();
    }
    let here = LOOKER.with(|l| match &*l.borrow() {
        Looker::Nobody => false,
        Looker::Thread(wake) => wake.send(()).is_err(),
        Looker::Here => true,
    });
    if here {
        follow_session();
    }
}

fn warp(to: Option<(i32, i32)>) {
    if let Some((x, y)) = to {
        put_cursor(x, y);
    }
}

/// Input marked [`INJECTED`] or [`INJECTED_SINK`] goes on without the engine
/// seeing it, but for an [`INJECTED`] button-up no longer over the veil (see
/// [`let_go_of_carried_drag`]), which is dropped.
unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        let up = button_of(wparam as u32, info).and_then(|(b, down)| (!down).then_some(b));
        if info.dwExtraInfo == INJECTED && up.is_some() {
            // The cursor may have come back to the server between putting
            // the up in and Windows taking it: then the up would land on a
            // real window there, the files with it.
            if let Err(why) = over_veil((info.pt.x, info.pt.y)) {
                if CARRIED.get().first_try() {
                    with_ctx(|c| {
                        c.log(format!("file drag: dropped our own button-up: {why}"));
                    });
                }
                return 1;
            }
        }
        if info.dwExtraInfo != INJECTED
            && info.dwExtraInfo != INJECTED_SINK
            && !handed_on_already(mouse_event_of(wparam as u32, info))
            && mouse_event(wparam as u32, info, true) == Some(true)
        {
            return 1;
        }
        if let Some(button) = up {
            CARRIED.set(CARRIED.get().went_up(button));
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// A mouse event as the helper hands it on.
fn mouse_event_of(msg: u32, info: &MSLLHOOKSTRUCT) -> helper::Event {
    helper::Event::Mouse {
        msg,
        data: info.mouseData,
        x: info.pt.x,
        y: info.pt.y,
    }
}

/// A key as the helper hands it on.
fn key_event_of(info: &KBDLLHOOKSTRUCT) -> helper::Event {
    helper::Event::Key {
        vk: info.vkCode,
        flags: info.flags,
        time: info.time,
    }
}

/// The button of the mouse event `msg`, and whether it went down.
fn button_of(msg: u32, info: &MSLLHOOKSTRUCT) -> Option<(u8, bool)> {
    Some(match msg {
        WM_LBUTTONDOWN => (BUTTON_LEFT, true),
        WM_LBUTTONUP => (BUTTON_LEFT, false),
        WM_RBUTTONDOWN => (BUTTON_RIGHT, true),
        WM_RBUTTONUP => (BUTTON_RIGHT, false),
        WM_MBUTTONDOWN => (BUTTON_MIDDLE, true),
        WM_MBUTTONUP => (BUTTON_MIDDLE, false),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let button = match info.mouseData >> 16 {
                1 => BUTTON_BACK,
                2 => BUTTON_FORWARD,
                _ => return None,
            };
            (button, msg == WM_XBUTTONDOWN)
        }
        _ => return None,
    })
}

/// The user's mouse event `msg`, from the hook or handed on by the helper:
/// whether it is swallowed; `None` without the capture state. `hooked` from
/// the hook: Windows moves the cursor only after it.
fn mouse_event(msg: u32, info: &MSLLHOOKSTRUCT, hooked: bool) -> Option<bool> {
    if hooked {
        LINK.with(|l| {
            if let Ok(mut l) = l.try_borrow_mut() {
                l.ahead.hooked();
            }
        });
    }
    if msg == WM_MOUSEMOVE {
        USER_MOVE.set((info.pt.x, info.pt.y));
    }
    let button = button_of(msg, info);
    let (swallow, to, up) = with_ctx(|c| {
        let here = !c.engine.is_remote();
        let s = c.on_mouse(msg, info, hooked);
        let clicked = c.engine.take_waiting_click();
        // One that went down here goes up here, wherever the cursor is now.
        let held = button.is_some_and(|(button, down)| {
            (here || !down)
                && crate::lock(&c.sink)
                    .as_ref()
                    .is_some_and(|s| s.holds(button, down))
        });
        if held {
            return (true, c.flush(), false);
        }
        if clicked {
            c.log(
                "file drag from a client: a click while the drop waits for the files, swallowed"
                    .into(),
            );
        }
        let to = c.flush();
        if hooked {
            // Windows works the next move out after the hook returns.
            c.back_from = None;
        }
        let up = c.sink_out.iter().any(|s| matches!(s, SinkCall::Up(_)));
        (s, to, up)
    })?;
    warp(to);
    if up {
        // Before the next button, which is to wait for this one's drop, and
        // with the cursor where it went up.
        hand_on_sink_calls();
    }
    if let (true, Some((button, false))) = (swallow, button) {
        CARRIED.set(CARRIED.get().let_go_by_user(button));
    }
    Some(swallow)
}

/// The user's key, from the hook or handed on by the helper: whether it is
/// swallowed; `None` without the capture state.
fn key_event(info: &KBDLLHOOKSTRUCT) -> Option<bool> {
    let down = info.flags & LLKHF_UP == 0;
    let extended = info.flags & LLKHF_EXTENDED != 0;
    let (swallow, to) = with_ctx(|c| {
        if down && c.engine.crossing().next_screen.is_some() {
            let desk = virtual_screen();
            if c.monitors.0 != desk {
                c.monitors = (desk, list_monitors().into_iter().map(|(r, _)| r).collect());
            }
            c.engine.set_monitors(&c.monitors.1);
        }
        let s = c
            .engine
            .on_key(info.vkCode, info.scanCode, extended, down, &mut c.out);
        // Windows' drag loop ends at Escape; the sink's drag would
        // keep its button down.
        if down && info.vkCode == u32::from(VK_ESCAPE) && !c.engine.is_remote() {
            queue_sink(&mut c.sink_out, SinkCall::Escape);
            end_again(&mut c.engine);
        }
        (s, c.flush())
    })?;
    warp(to);
    Some(swallow)
}

/// Whether the modifier key of an evdev code is down, as Windows knows: the
/// hook misses keys while a window above this process's integrity level is in
/// front or the input is on another desktop. Not told while such a window is
/// in front, where Windows does not tell, nor for other keys, whose virtual
/// key depends on the layout.
fn key_state(code: u32) -> Option<bool> {
    let vk = match code {
        29 => 0xA2,  // VK_LCONTROL
        97 => 0xA3,  // VK_RCONTROL
        56 => 0xA4,  // VK_LMENU
        100 => 0xA5, // VK_RMENU
        42 => 0xA0,  // VK_LSHIFT
        54 => 0xA1,  // VK_RSHIFT
        125 => 0x5B, // VK_LWIN
        126 => 0x5C, // VK_RWIN
        _ => return None,
    };
    if LINK.with(|l| l.try_borrow().is_ok_and(|l| l.may_be_raised())) {
        return None;
    }
    // SAFETY: a plain call.
    Some(unsafe { GetAsyncKeyState(vk) } < 0)
}

/// Whether the buttons `held` of a file drag from a client went up though no
/// one told: Windows has none down as `state` says, asked only once the sink
/// put them in `down`, the press having been the client's before. Where
/// `state` cannot tell, by whether the drag is `over`.
fn drop_unseen(held: u32, down: u32, over: bool, state: impl FnOnce() -> Option<bool>) -> bool {
    match state() {
        Some(down) if down => false,
        Some(_) => over || held & !down == 0,
        None => over,
    }
}

/// Whether a mouse button is down, as Windows knows, which the strips of the
/// drag source come up by too: the hook may miss a press as [`key_state`]
/// says. "Up" is not believed while such a window is in front.
fn button_state() -> Option<bool> {
    let down = sink_button_is_down();
    if !down && LINK.with(|l| l.try_borrow().is_ok_and(|l| l.may_be_raised())) {
        return None;
    }
    Some(down)
}

/// Puts [`VK_NOTHING`] in down and up, marked [`INJECTED`].
fn put_nothing_key() {
    let inputs = [0, KEYEVENTF_KEYUP].map(|flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_NOTHING,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECTED,
            },
        },
    });
    // SAFETY: the list is as long as said.
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
}

/// Input marked [`INJECTED`] goes on without the engine seeing it.
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code != HC_ACTION as i32 {
        return unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
    }
    let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
    KEY_AT.set(Some(info.time));
    pass_key_once(
        info,
        || {
            info.dwExtraInfo != INJECTED
                && !handed_on_already(key_event_of(info))
                && key_event(info) == Some(true)
        },
        || unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) },
    )
}

/// Swallows the key `info` if `take` says so, else hands it to the `next`
/// hook. That one may be this capture's own: [`hook_again`] leaves the old
/// one in for a moment behind the new one, and it is not to take the key
/// again.
fn pass_key_once(
    info: &KBDLLHOOKSTRUCT,
    take: impl FnOnce() -> bool,
    next: impl FnOnce() -> LRESULT,
) -> LRESULT {
    thread_local! {
        /// The key now with the hooks behind this one.
        static PASSING: std::cell::Cell<Option<[u32; 4]>> = const { std::cell::Cell::new(None) };
    }
    let key = Some([info.vkCode, info.scanCode, info.flags, info.time]);
    if PASSING.get() == key {
        return next();
    }
    if take() {
        return 1;
    }
    let before = PASSING.replace(key);
    let result = next();
    PASSING.set(before);
    result
}

/// The cursor went over to the client carrying a file drag whose buttons
/// are still down here. The server's cursor was seen next to the client's:
/// Windows' drag loop (`DoDragDrop`) presumably holds the mouse capture and
/// sets the cursor itself, which the veil cannot hide, and the hook swallows
/// the real button-up, which goes to the client, so the drag here would go
/// on until the cursor comes back. Escape (see `WinSource::crossed`) may not
/// end it. Puts that up in now, marked [`INJECTED`], so the drag loop ends
/// over the veil, which takes no drop, and lets go of the capture. Only while
/// the veil is the window under the cursor: over any other window the files
/// could be dropped there.
///
/// The hooks pass the marked up on without the engine seeing it: to the
/// engine the buttons are still held on the client, and the user's own
/// release later goes to the client as before.
///
/// The up may not get in: the cursor is not over the veil yet, or is not any
/// more as Windows takes the up, which the hook then drops. So this runs
/// again on [`DRAG_UP_TIMER`] until the hook let the up through, or Windows
/// has no button down any more. If the cursor comes back first, the button is
/// the user's again as long as they hold it. Let go on the client, it would
/// stay down here for good: the veil stays up then, now where the cursor is,
/// until the up got in.
fn let_go_of_carried_drag() {
    let window = WINDOW.with(|w| w.get());
    let remote = with_ctx(|c| c.engine.is_remote()) == Some(true);
    let mut carried = CARRIED.get();
    if carried.tries > 0 && button_state() == Some(false) {
        // Windows took the up without the hook: measured, every other time
        // with the mouse pushed on at the border.
        carried = Carried::NONE;
        CARRIED.set(carried);
    }
    let buttons = carried.to_put_in(remote);
    if buttons == 0 || carried.tries >= DRAG_UP_TRIES {
        if !window.is_null() {
            unsafe { KillTimer(window, DRAG_UP_TIMER) };
        }
        if !remote {
            hide_veil();
            CARRIED.set(Carried::NONE);
        }
        if buttons != 0 {
            with_ctx(|c| {
                c.log(format!(
                    "file drag: the button-up (buttons {buttons:#x}) did not get in here in {} tries: {} down on this computer",
                    carried.tries,
                    if remote { "until the cursor is back it stays" } else { "until the next click it stays" }
                ))
            });
        }
        return;
    }
    CARRIED.set(carried.tried());
    if !window.is_null() {
        unsafe { SetTimer(window, DRAG_UP_TIMER, POLL_EVERY_MS, None) };
    }
    let put = cursor_pos()
        .ok_or_else(|| format!("no cursor position: {}", std::io::Error::last_os_error()))
        .and_then(|at| {
            if !remote && let Some(m) = monitor_at(at) {
                show_veil(m);
            }
            over_veil(at)?;
            put_ups(buttons)?;
            Ok(at)
        });
    match put {
        Ok((x, y)) if proto::status::verbose() => with_ctx(|c| {
            c.log(format!(
                "file drag: put the button-up (buttons {buttons:#x}) in here over the veil at ({x}, {y}), so the drag on this computer ends"
            ))
        }),
        Err(why) if CARRIED.get().first_try() => with_ctx(|c| {
            c.log(format!(
                "file drag: did not put the button-up (buttons {buttons:#x}) in here yet: {why}"
            ))
        }),
        _ => None,
    };
}

/// Whether the veil takes a button at `pt`, as the hook or `GetCursorPos`
/// has it. The hook may have it past the border, where there is no window:
/// it is where Windows holds the cursor that counts. Else why not.
fn over_veil(pt: (i32, i32)) -> Result<(), String> {
    let (x, y) = on_monitor(pt);
    let veil = VEIL.with(|v| v.get());
    let under = unsafe { WindowFromPoint(POINT { x, y }) };
    if !veil.is_null() && under == veil {
        return Ok(());
    }
    Err(format!(
        "the window under the cursor at ({x}, {y}) is {under:?} \"{}\", not the veil",
        class_of(under)
    ))
}

/// Puts the up of each of `buttons` in, marked [`INJECTED`].
fn put_ups(buttons: u32) -> Result<(), String> {
    let inputs: Vec<INPUT> = BUTTON_UPS
        .iter()
        .filter(|&&(button, ..)| buttons & (1u32 << button) != 0)
        .map(|&(_, flags, data)| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: INJECTED,
                },
            },
        })
        .collect();
    let n = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
    if n as usize == inputs.len() {
        return Ok(());
    }
    Err(format!(
        "SendInput put in {n} of {}: {}",
        inputs.len(),
        std::io::Error::last_os_error()
    ))
}

/// The buttons of a file drag carried to the client, bit `n` for button `n`,
/// that Windows still has down here (see [`let_go_of_carried_drag`]).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Carried {
    /// Down here, as far as is known: the hook let no up of it through yet.
    down: u32,
    /// Of those, the ones the user let go of meanwhile, which went to the
    /// client only.
    let_go: u32,
    /// How many times the up was put in, or could not be.
    tries: u32,
}

impl Carried {
    const NONE: Carried = Carried {
        down: 0,
        let_go: 0,
        tries: 0,
    };

    /// The cursor went over with `buttons` held for the drag. What the user
    /// let go of before is still to go up.
    fn over(self, buttons: u32) -> Carried {
        Carried {
            down: self.let_go | buttons,
            let_go: self.let_go & !buttons,
            tries: 0,
        }
    }

    /// The buttons whose up is to be put in, with the cursor on a client
    /// (`remote`) or back here.
    fn to_put_in(self, remote: bool) -> u32 {
        if remote { self.down } else { self.let_go }
    }

    fn tried(self) -> Carried {
        Carried {
            tries: self.tries.saturating_add(1),
            ..self
        }
    }

    /// Whether the try that is on is the first.
    fn first_try(self) -> bool {
        self.tries == 1
    }

    /// The tries are counted anew.
    fn anew(self) -> Carried {
        Carried { tries: 0, ..self }
    }

    /// An up of `button` went on to Windows.
    fn went_up(self, button: u8) -> Carried {
        let b = 1u32 << button;
        Carried {
            down: self.down & !b,
            let_go: self.let_go & !b,
            ..self
        }
    }

    /// The user's up of `button` was swallowed.
    fn let_go_by_user(self, button: u8) -> Carried {
        Carried {
            let_go: self.let_go | self.down & (1u32 << button),
            ..self
        }
    }
}

/// The drag that is back on the server ([`press_again`]).
struct Again {
    /// The capture thread.
    thread: u32,
    /// The flag of a press asked of it.
    asked: Option<Arc<AtomicBool>>,
    /// That of the last drag pressed for.
    pressed: Option<Arc<AtomicBool>>,
}

static AGAIN: Mutex<Again> = Mutex::new(Again {
    thread: 0,
    asked: None,
    pressed: None,
});

/// Has the button of a file drag that is back on the server, which
/// [`let_go_of_carried_drag`] let go of, put in down again under the cursor;
/// sets `off` when it is not, and when Escape goes down after it.
pub(crate) fn press_again(off: Arc<AtomicBool>) {
    let mut again = crate::lock(&AGAIN);
    // SAFETY: a plain call; it fails once the thread ended.
    if unsafe { PostThreadMessageW(again.thread, WM_PRESS, 0, 0) } != 0 {
        again.asked = Some(off);
    } else {
        off.store(true, Ordering::SeqCst);
    }
}

/// Escape went down on the server: no drag goes on, nor is one pressed for
/// that is just back. Windows' loop hears only of an Escape in the window in
/// front, not one of the drag's thread, and may miss it.
fn end_again(engine: &mut Engine) {
    engine.take_back_buttons();
    if let Some(off) = crate::lock(&AGAIN).pressed.take() {
        off.store(true, Ordering::SeqCst);
    }
}

/// [`press_again`], on the capture thread: the hook has each button before
/// Windows does, so the user's button-up comes after this press, or was seen
/// and goes in with it. Not with a window run as administrator in front,
/// where it may not be seen.
fn put_press_again() {
    let Some(off) = crate::lock(&AGAIN).asked.take() else {
        return;
    };
    let raised = LINK.with(|l| l.try_borrow().is_ok_and(|l| l.may_be_raised()));
    let back = with_ctx(|c| c.engine.take_back_buttons()).flatten();
    let put = match back.filter(|_| !raised) {
        None => Err("its button is not known to be down".to_string()),
        Some((buttons, held)) => (BUTTON_LEFT..=BUTTON_FORWARD)
            .filter(|b| buttons & 1 << b != 0)
            .flat_map(|b| [(b, true), (b, false)])
            .filter(|&(_, down)| down || !held)
            .map(|(b, down)| sink_button(b, down))
            .collect::<Result<Vec<_>, _>>()
            .and_then(|inputs| send_sink(&inputs)),
    };
    if let Err(e) = put {
        log!("file drag: it does not go on here: {e}");
        off.store(true, Ordering::SeqCst);
    } else {
        crate::lock(&AGAIN).pressed = Some(off);
    }
}

/// Puts `button` in down or up for the server sink, marked
/// [`INJECTED_SINK`] so the hooks pass it on without the engine seeing it.
pub(crate) fn put_sink_button(button: u8, down: bool) -> Result<(), String> {
    send_sink(&[sink_button(button, down)?])
}

/// Whether Windows has a button down, as it does right after
/// [`put_sink_button`] put one in, unless a window run as administrator is in
/// front.
pub(crate) fn sink_button_is_down() -> bool {
    // VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2.
    // SAFETY: plain calls.
    [1, 2, 4, 5, 6]
        .into_iter()
        .any(|vk| unsafe { GetAsyncKeyState(vk) } < 0)
}

/// [`put_sink_button`] at `at`, with the cursor back where it was right
/// after: all of it in one go, which no other input comes between.
pub(crate) fn put_sink_button_at(button: u8, down: bool, at: (i32, i32)) -> Result<(), String> {
    let input = sink_button(button, down)?;
    let (mut seen, _) = USER_MOVE.get();
    let back = cursor_pos().ok_or("no cursor position")?;
    let _away = Away::to(seen, back);
    send_sink(&[sink_move(at), input, sink_move(back)])?;
    // The user moved the mouse between the two: the cursor goes where that
    // put it.
    for _ in 0..8 {
        let (now, to) = USER_MOVE.get();
        if now == seen || cursor_pos() == Some(to) {
            break;
        }
        send_sink(&[sink_move(to)])?;
        seen = now;
    }
    Ok(())
}

/// Where the user's last move of the mouse put the cursor, for
/// [`put_sink_button_at`] on another thread.
struct UserMove {
    /// How many there were.
    count: AtomicU32,
    /// `x` in the upper half, `y` in the lower one.
    at: AtomicU64,
}

static USER_MOVE: UserMove = UserMove {
    count: AtomicU32::new(0),
    at: AtomicU64::new(0),
};

impl UserMove {
    fn set(&self, (x, y): (i32, i32)) {
        let at = u64::from(x as u32) << 32 | u64::from(y as u32);
        self.at.store(at, Ordering::Release);
        self.count.fetch_add(1, Ordering::AcqRel);
    }

    fn get(&self) -> (u32, (i32, i32)) {
        let count = self.count.load(Ordering::Acquire);
        let at = self.at.load(Ordering::Acquire);
        (count, ((at >> 32) as u32 as i32, at as u32 as i32))
    }
}

/// [`put_sink_button_at`] has the cursor away from the user's place: the
/// moves there were, and that place.
static AWAY: Mutex<Option<(u32, (i32, i32))>> = Mutex::new(None);

/// Sets [`AWAY`] while it lives.
struct Away;

impl Away {
    fn to(seen: u32, back: (i32, i32)) -> Away {
        *crate::lock(&AWAY) = Some((seen, back));
        Away
    }
}

impl Drop for Away {
    fn drop(&mut self) {
        *crate::lock(&AWAY) = None;
    }
}

/// Where the user has the cursor, for [`put_sink_button_at`]: not where that
/// puts it for a moment, as a button of the user's may come right then.
pub(crate) fn sink_spot() -> Option<proto::Spot> {
    let away = |a: (u32, (i32, i32))| match USER_MOVE.get() {
        (now, to) if now != a.0 => to,
        _ => a.1,
    };
    let at = match *crate::lock(&AWAY) {
        Some(a) => Some(away(a)),
        None => cursor_pos(),
    };
    // It may have gone there since.
    let since = crate::lock(&AWAY).map(away);
    since.or(at).map(|(x, y)| proto::Spot {
        x,
        y,
        ..Default::default()
    })
}

fn sink_button(button: u8, down: bool) -> Result<INPUT, String> {
    let table = if down { &BUTTON_DOWNS } else { &BUTTON_UPS };
    let Some(&(_, flags, data)) = table.iter().find(|&&(b, ..)| b == button) else {
        return Err(format!("no such button {button}"));
    };
    Ok(sink_mouse(0, 0, data, flags))
}

/// A move of the cursor to pixel `to`.
fn sink_move((x, y): (i32, i32)) -> INPUT {
    let desk = virtual_screen();
    sink_mouse(
        normalized(x, desk.left, desk.right),
        normalized(y, desk.top, desk.bottom),
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )
}

/// The absolute coordinate (0 to 65535 over `from..to`) Windows turns into
/// pixel `p`: it maps `n` to `from + floor(n * size / 65536)`.
fn normalized(p: i32, from: i32, to: i32) -> i32 {
    let size = i64::from(to - from).max(1);
    let off = i64::from(p - from).clamp(0, size - 1);
    ((off * 65536 + size - 1) / size).min(65535) as i32
}

fn sink_mouse(dx: i32, dy: i32, data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECTED_SINK,
            },
        },
    }
}

fn send_sink(inputs: &[INPUT]) -> Result<(), String> {
    let n = inputs.len() as u32;
    if unsafe { SendInput(n, inputs.as_ptr(), size_of::<INPUT>() as i32) } == n {
        Ok(())
    } else {
        Err(format!("SendInput: {}", std::io::Error::last_os_error()))
    }
}

/// Hands the server sink the calls the hook queued for it. The sink runs
/// them on a thread of its own: its drag window is made there, not on this
/// thread, which every mouse move and key waits for.
fn hand_on_sink_calls() {
    let Some((slot, calls)) = with_ctx(|c| (c.sink.clone(), std::mem::take(&mut c.sink_out)))
    else {
        return;
    };
    let Some(sink) = crate::lock(&slot).clone() else {
        return;
    };
    for call in calls {
        match call {
            SinkCall::Start { id, names, buttons } => sink.start(id, names, buttons),
            SinkCall::Up(button) => sink.up(button),
            SinkCall::Leave => sink.leave(),
            SinkCall::Escape => sink.escape(),
            SinkCall::Stop => sink.stop(),
        }
    }
}

/// The window class of `hwnd`, for the log.
fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_INPUT if !MOVES_FROM_HOOK => {
            let mut moves: Vec<RawMove> = read_raw_mouse(lparam).into_iter().collect();
            moves.extend(drain_raw_buffer());
            if !moves.is_empty() {
                warp(
                    with_ctx(|c| {
                        for raw in moves {
                            c.on_raw(raw);
                        }
                        c.flush()
                    })
                    .flatten(),
                );
            }
        }
        WM_WTSSESSION_CHANGE => {
            session_changed(wparam as u32);
            return 0;
        }
        WM_TIMER if wparam == STATS_TIMER => {
            let remote = with_ctx(|c| {
                let (mut lost, seen) = (c.mouse_hook_lost(), c.stats.hook_moves > 0);
                if lost && cursor_pos().is_some_and(|at| c.let_go_unheld(at)) {
                    // Not lost: Windows gives it no moves now.
                    lost = false;
                    // Where the cursor is already: there is nowhere to put it.
                    c.flush();
                }
                if lost {
                    rehook_mouse(tell_loss(&mut c.loss_told, lost, seen));
                } else {
                    tell_loss(&mut c.loss_told, lost, seen);
                }
                c.keep_anchor();
                c.check_unseen();
                c.log_stats();
                c.engine.is_remote()
            });
            warp(
                with_ctx(|c| {
                    c.engine.follow_held(&mut c.out);
                    c.flush()
                })
                .flatten(),
            );
            if remote == Some(true) {
                rehook_keyboard();
            }
            follow_desktop(false);
            look_for_helper();
            with_ctx(|c| c.follow_helper(true));
            return 0;
        }
        WM_TIMER if wparam == UNHELD_TIMER => {
            look_at_unheld();
            return 0;
        }
        WM_TIMER if wparam == DRAG_UP_TIMER => {
            let_go_of_carried_drag();
            return 0;
        }
        WM_TIMER if wparam == POLL_TIMER => {
            warp(with_ctx(|c| c.poll_border()).flatten());
            return 0;
        }
        helper::RAISED => {
            let raised = wparam != 0;
            let was = LINK.with(|l| {
                let mut l = l.borrow_mut();
                l.answered = true;
                l.token = lparam as usize;
                if raised && !l.raised {
                    // Also a mouse that is pushed on at the border goes over.
                    l.looks.begin(None, tick(), last_input());
                }
                std::mem::replace(&mut l.raised, raised)
            });
            if was != raised {
                say(if raised {
                    "the input helper says a window above this process's integrity level is in front".into()
                } else {
                    "the input helper says no window above this process's integrity level is in front".into()
                });
            }
            with_ctx(|c| c.follow_helper(false));
            return 0;
        }
        helper::EDGE => {
            let at = helper::unpack_xy(lparam);
            // SAFETY: a plain call, of the message handled here.
            let sent = unsafe { GetMessageTime() } as u32;
            warp(with_ctx(|c| c.touched(wparam, at, sent)).flatten());
            return 0;
        }
        helper::MOUSE => {
            let (msg, data) = helper::unpack_mouse(wparam);
            let (x, y) = helper::unpack_xy(lparam);
            let info = MSLLHOOKSTRUCT {
                pt: POINT { x, y },
                mouseData: data,
                flags: 0,
                time: 0,
                dwExtraInfo: 0,
            };
            return answer_handed_on(mouse_event_of(msg, &info), || {
                mouse_event(msg, &info, false)
            });
        }
        helper::KEY => {
            let (vk, scan) = helper::unpack_key(wparam);
            let (flags, time) = helper::unpack_key_flags(lparam);
            let info = KBDLLHOOKSTRUCT {
                vkCode: vk,
                scanCode: scan,
                flags,
                time,
                dwExtraInfo: 0,
            };
            return answer_handed_on(key_event_of(&info), || key_event(&info));
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Installs the keyboard hook again, in front of every other one, then
/// removes the old one. Windows calls the most recently installed low-level
/// hook first, and a program that takes the keyboard for itself, such as the
/// Remote Desktop client in full screen, installs its hook when it is
/// activated and does not pass keys on: without this, keys typed while the
/// cursor is on the client would never reach us.
fn rehook_keyboard() {
    let (old, hinstance) = KBD_HOOK.with(|k| k.get());
    if hinstance.is_null() {
        return;
    }
    hook_again(keyboard_hook, old, hinstance, |new| {
        KBD_HOOK.with(|k| k.set((new, hinstance)))
    });
}

/// Installs the low-level keyboard hook `proc_` in front, tells `put` of it
/// and removes `old`, which is this thread's too.
///
/// Keys that came before the new one was in wait for this thread to call
/// `old`. Removed first, it would take them along: Windows goes on as if no
/// hook had wanted them, so a key typed for the client would go to the
/// window in front here, and one let go of would stay down on the client.
/// So they are handled first, as in any call that looks for messages.
fn hook_again(proc_: HookProc, old: HHOOK, hinstance: *mut c_void, put: impl FnOnce(HHOOK)) {
    let new = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(proc_), hinstance, 0) };
    if new.is_null() {
        return;
    }
    put(new);
    if !old.is_null() {
        // SAFETY: plain calls; `msg` is written into, and nothing is taken
        // off the queue.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
            UnhookWindowsHookEx(old);
        }
    }
}

/// Installs the mouse hook again and removes the old one, which Windows
/// took out already (a hook that does not answer within LowLevelHooksTimeout
/// is removed without a word, as while a UAC prompt was up, say). Said when
/// `tell`.
fn rehook_mouse(tell: bool) {
    let (old, hinstance) = MOUSE_HOOK.with(|k| k.get());
    if hinstance.is_null() {
        return;
    }
    let new = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), hinstance, 0) };
    if new.is_null() {
        let e = std::io::Error::last_os_error();
        if tell {
            log!("the mouse hook is gone and could not be put back: {e}");
        }
        return;
    }
    MOUSE_HOOK.with(|k| k.set((new, hinstance)));
    if !old.is_null() {
        unsafe { UnhookWindowsHookEx(old) };
    }
    if tell {
        log!("the mouse hook was gone or saw nothing; put back");
    }
}

/// Whether to say that the mouse hook was `lost`: once until it has `seen` a
/// move again. With a window above this process's integrity level in front
/// and no helper it sees none, put back or not, for as long as that lasts.
fn tell_loss(told: &mut bool, lost: bool, seen: bool) -> bool {
    let tell = lost && !*told;
    *told = (*told || lost) && !seen;
    tell
}

/// Another window came to the front: it may have hooked the keyboard.
unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    if with_ctx(|c| c.engine.is_remote()) == Some(true) {
        rehook_keyboard();
        look_for_unheld();
    } else {
        look_ahead();
    }
}

/// Looks for the cursor at a client's border from now on, with an input helper
/// that is yet to say whether the window that came in front is above this
/// process's integrity level (see [`helper::Ahead`]). A cursor that stays
/// where it is does not go over by that.
fn look_ahead() {
    // None while the input is on another desktop.
    let Some(at) = cursor_pos() else {
        return;
    };
    let began = LINK.with(|l| {
        let mut l = l.borrow_mut();
        if !l.linked() {
            return false;
        }
        l.ahead.begin(Instant::now());
        !l.polling
    });
    if began {
        with_ctx(|c| c.follow_helper(false));
        LINK.with(|l| l.borrow_mut().looks.begin(Some(at), tick(), last_input()));
    }
}

/// Starts [`UNHELD_TIMER`].
fn look_for_unheld() {
    let window = WINDOW.with(|w| w.get());
    if window.is_null() || LINK.with(|l| l.borrow().linked()) {
        return;
    }
    with_ctx(|c| (c.unheld_looks, c.unheld_moves) = (0, c.stats.hook_moves));
    unsafe { SetTimer(window, UNHELD_TIMER, POLL_EVERY_MS, None) };
}

/// Gives the cursor back once the mouse moved it unseen by the hook, on
/// [`UNHELD_TIMER`], which ends then, or when the cursor is back or can be
/// held.
fn look_at_unheld() {
    let goes_on = with_ctx(|c| {
        if !MOVES_FROM_HOOK || !c.engine.is_remote() {
            return false;
        }
        // The moves are counted anew each second.
        let hooked = std::mem::replace(&mut c.unheld_moves, c.stats.hook_moves);
        let hooked = c.stats.hook_moves > hooked;
        c.unheld_looks = c.unheld_looks.saturating_add(1);
        let Some(at) = cursor_pos() else {
            return true;
        };
        if !hooked && c.let_go_unheld(at) {
            c.flush();
            return false;
        }
        if c.unheld_looks != UNHELD_LOOKS {
            return true;
        }
        let unheld = !can_hold(at);
        if unheld {
            c.log(
                "a window above this process's integrity level is in front and no input helper \
                 runs: the cursor is given back once the mouse moves"
                    .into(),
            );
        }
        unheld
    });
    let window = WINDOW.with(|w| w.get());
    if goes_on != Some(true) && !window.is_null() {
        unsafe { KillTimer(window, UNHELD_TIMER) };
    }
}

/// The input went to another desktop (Ctrl+Alt+Del, a UAC prompt), or came
/// back.
unsafe extern "system" fn desktop_switched(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    follow_desktop(true);
    if with_ctx(|c| c.engine.is_remote()) == Some(false) {
        look_ahead();
    }
}

/// The desktop that gets the input. Asked for from the message loop only, not
/// from the hooks.
fn input_desktop() -> InputDesktop {
    const DESKTOP_READOBJECTS: u32 = 1;
    const ERROR_ACCESS_DENIED: i32 = 5;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> *mut c_void;
        fn CloseDesktop(desk: *mut c_void) -> i32;
    }
    // SAFETY: plain calls; the handle is closed here.
    unsafe {
        let desk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desk.is_null() {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(ERROR_ACCESS_DENIED) => InputDesktop::Denied,
                _ => InputDesktop::Unknown,
            };
        }
        let name = desktop_name(desk);
        CloseDesktop(desk);
        name.map_or(InputDesktop::Unknown, InputDesktop::Named)
    }
}

/// The name of this thread's desktop, `Default` when Windows does not tell.
fn own_desktop() -> String {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetThreadDesktop(thread: u32) -> *mut c_void;
    }
    // SAFETY: plain calls; this handle is not to be closed.
    let desk = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    desktop_name(desk).unwrap_or_else(|| "Default".into())
}

/// The name of the open desktop `desk`.
fn desktop_name(desk: *mut c_void) -> Option<String> {
    const UOI_NAME: i32 = 2;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetUserObjectInformationW(
            object: *mut c_void,
            index: i32,
            info: *mut c_void,
            len: u32,
            needed: *mut u32,
        ) -> i32;
    }
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    // SAFETY: the buffer is as long as said; a bad handle fails the call.
    let ok = unsafe {
        GetUserObjectInformationW(
            desk,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            size_of::<[u16; 256]>() as u32,
            &mut needed,
        )
    };
    let len = buf.iter().position(|&c| c == 0)?;
    (ok != 0).then(|| String::from_utf16_lossy(&buf[..len]))
}

/// Looks at whether the input is on this thread's desktop (see
/// [`Desktop::here`]), and lets go on the client of what may have gone up
/// elsewhere (see [`Desktop::look`]). `switched`: Windows told of a switch;
/// else at the timer, in case it did not.
fn follow_desktop(switched: bool) {
    warp(
        with_ctx(|c| {
            let here = Desktop::here(cursor_pos().is_some(), &c.own_desktop, input_desktop);
            if !c.desktop.look(switched, here) {
                return None;
            }
            if c.engine.let_go_unseen(&mut c.out) {
                c.log(
                    "the input went to another desktop: let go of the keys and buttons held on the client"
                        .into(),
                );
            }
            c.flush()
        })
        .flatten(),
    );
}

enum RawMove {
    Relative(i32, i32),
    Absolute { x: i32, y: i32, virtual_desk: bool },
}

fn read_raw_mouse(lparam: LPARAM) -> Option<RawMove> {
    let mut raw: RAWINPUT = unsafe { zeroed() };
    let mut size = size_of::<RAWINPUT>() as u32;
    let n = unsafe {
        GetRawInputData(
            lparam as HRAWINPUT,
            RID_INPUT,
            &mut raw as *mut RAWINPUT as *mut c_void,
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if n == u32::MAX {
        return None;
    }
    raw_move_of(&raw)
}

fn raw_move_of(raw: &RAWINPUT) -> Option<RawMove> {
    if raw.header.dwType != RIM_TYPEMOUSE {
        return None;
    }
    let m = unsafe { raw.data.mouse };
    if m.usFlags & MOUSE_MOVE_ABSOLUTE != 0 {
        Some(RawMove::Absolute {
            x: m.lLastX,
            y: m.lLastY,
            virtual_desk: m.usFlags & MOUSE_VIRTUAL_DESKTOP != 0,
        })
    } else {
        Some(RawMove::Relative(m.lLastX, m.lLastY))
    }
}

/// Every raw input report waiting for this thread, read with
/// GetRawInputBuffer, oldest first.
fn drain_raw_buffer() -> Vec<RawMove> {
    thread_local! {
        static BUF: RefCell<Vec<u64>> = RefCell::new(vec![0u64; 8192]);
    }
    let header = size_of::<RAWINPUTHEADER>() as u32;
    let mut out = Vec::new();
    BUF.with(|b| {
        let mut buf = b.borrow_mut();
        let bytes = (buf.len() * size_of::<u64>()) as u32;
        let base = buf.as_mut_ptr() as *mut u8;
        loop {
            let mut size = bytes;
            let n = unsafe { GetRawInputBuffer(base as *mut RAWINPUT, &mut size, header) };
            if n == 0 || n == u32::MAX {
                break;
            }
            let mut at = 0usize;
            for _ in 0..n {
                if at + size_of::<RAWINPUTHEADER>() > bytes as usize {
                    break;
                }
                // SAFETY: the buffer is 8-byte aligned and Windows wrote `n`
                // records into it, each at the 8-byte boundary after the last.
                let raw = unsafe { &*(base.add(at) as *const RAWINPUT) };
                let len = raw.header.dwSize as usize;
                if len == 0 {
                    break;
                }
                if let Some(m) = raw_move_of(raw) {
                    out.push(m);
                }
                at += (len + 7) & !7;
            }
        }
    });
    out
}

unsafe extern "system" fn veil_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            unsafe { SetCursor(null_mut()) };
            // Blank now: the cursor can go on the anchor without being seen.
            with_ctx(|c| c.on_blank());
            1
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_veil(hinstance: *mut c_void) {
    let class = wide("FloeVeil");
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(veil_proc),
        hInstance: hinstance,
        lpszClassName: class.as_ptr(),
        ..unsafe { zeroed() }
    };
    unsafe { RegisterClassExW(&wc) };
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        log!(
            "no veil for the cursor: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    // Alpha 1, not 0: a fully transparent window lets the mouse through.
    unsafe { SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA) };
    VEIL.with(|v| v.set(hwnd));
}

fn show_veil(r: Rect) {
    let hwnd = VEIL.with(|v| v.get());
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            r.left,
            r.top,
            r.width(),
            r.height(),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    };
}

fn hide_veil() {
    let hwnd = VEIL.with(|v| v.get());
    if !hwnd.is_null() {
        unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Window, timer and hooks of one capture thread.
struct Resources {
    class: Vec<u16>,
    hinstance: *mut c_void,
    hwnd: HWND,
    raw_registered: bool,
    /// Tells us when another window comes to the front.
    foreground: HWINEVENTHOOK,
    /// Tells us when the input goes to another desktop or comes back.
    desktop: HWINEVENTHOOK,
    /// The window gets the session's notifications (`WM_WTSSESSION_CHANGE`).
    session_notes: bool,
}

impl Resources {
    fn new() -> Result<Self, String> {
        let class = wide("InputCaptureWindow");
        let hinstance = unsafe { GetModuleHandleW(null()) };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            lpszClassName: class.as_ptr(),
            ..unsafe { zeroed() }
        };
        unsafe { RegisterClassExW(&wc) };
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                hinstance,
                null(),
            )
        };
        create_veil(hinstance);
        WINDOW.with(|w| w.set(hwnd));
        let res = Resources {
            class,
            hinstance,
            hwnd,
            raw_registered: false,
            foreground: null_mut(),
            desktop: null_mut(),
            session_notes: false,
        };
        if hwnd.is_null() {
            return Err(format!(
                "CreateWindowExW failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut res = res;
        if !MOVES_FROM_HOOK {
            let device = RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x02,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            };
            if unsafe { RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) }
                == 0
            {
                return Err(format!(
                    "RegisterRawInputDevices failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            res.raw_registered = true;
        }
        unsafe { SetTimer(hwnd, STATS_TIMER, 1000, None) };
        // The lock comes at once through these, else at the session thread's
        // look each second.
        res.session_notes =
            unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) } != 0;
        Ok(res)
    }

    fn hook(&mut self) -> Result<(), String> {
        let hooks: [(i32, HookProc); 2] =
            [(WH_MOUSE_LL, mouse_hook), (WH_KEYBOARD_LL, keyboard_hook)];
        for (id, proc_) in hooks {
            let h = unsafe { SetWindowsHookExW(id, Some(proc_), self.hinstance, 0) };
            if h.is_null() {
                return Err(format!(
                    "SetWindowsHookExW({id}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            if id == WH_KEYBOARD_LL {
                KBD_HOOK.with(|k| k.set((h, self.hinstance)));
            } else {
                MOUSE_HOOK.with(|k| k.set((h, self.hinstance)));
            }
        }
        self.foreground = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                null_mut(),
                Some(foreground_changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        self.desktop = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_DESKTOPSWITCH,
                EVENT_SYSTEM_DESKTOPSWITCH,
                null_mut(),
                Some(desktop_switched),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        Ok(())
    }
}

/// Removes the mouse and keyboard hooks, if they are in.
fn unhook() {
    for hook in [&MOUSE_HOOK, &KBD_HOOK] {
        let (h, _) = hook.with(|k| k.replace((null_mut(), null_mut())));
        if !h.is_null() {
            // SAFETY: a hook of this thread, removed once.
            unsafe { UnhookWindowsHookEx(h) };
        }
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        unhook();
        unsafe {
            if !self.foreground.is_null() {
                UnhookWinEvent(self.foreground);
            }
            if !self.desktop.is_null() {
                UnhookWinEvent(self.desktop);
            }
            let veil = VEIL.with(|v| v.replace(null_mut()));
            if !veil.is_null() {
                DestroyWindow(veil);
            }
            if self.raw_registered {
                let device = RAWINPUTDEVICE {
                    usUsagePage: 0x01,
                    usUsage: 0x02,
                    dwFlags: RIDEV_REMOVE,
                    hwndTarget: null_mut(),
                };
                RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32);
            }
            if self.session_notes {
                WTSUnRegisterSessionNotification(self.hwnd);
            }
            if !self.hwnd.is_null() {
                KillTimer(self.hwnd, STATS_TIMER);
                KillTimer(self.hwnd, UNHELD_TIMER);
                KillTimer(self.hwnd, DRAG_UP_TIMER);
                DestroyWindow(self.hwnd);
            }
            WINDOW.with(|w| w.set(null_mut()));
            UnregisterClassW(self.class.as_ptr(), self.hinstance);
        }
    }
}

fn capture_thread(
    p: CaptureParams,
    stop: &AtomicBool,
    ready: mpsc::SyncSender<Result<u32, String>>,
) {
    proto::prio::raise_current_thread("capture");
    let mut res = match Resources::new() {
        Ok(r) => r,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    log_screens(p.engine.plan());
    CTX.with(|c| {
        *c.borrow_mut() = Some(Ctx {
            roots: p.engine.roots(),
            monitors: (
                Rect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                Vec::new(),
            ),
            engine: p
                .engine
                .with_key_state(key_state)
                .with_button_state(button_state)
                .with_second_button_ending(),
            motion: p.motion,
            events: p.events,
            out: Vec::new(),
            anchor: Anchor::default(),
            stats: Stats::default(),
            loss_told: false,
            last_abs: None,
            last_pt: None,
            back_from: None,
            unheld_looks: 0,
            unheld_moves: 0,
            hold_pending: None,
            back: None,
            sink: p.sink,
            sink_out: Vec::new(),
            local_pt: cursor_pos(),
            desktop: Desktop::default(),
            own_desktop: own_desktop(),
        })
    });
    // Before the hooks are in, as it may wait for the Terminal Services. The
    // cursor is on the server: there is none to bring back. A change from
    // here on is told of by a notification.
    look_at_session();
    if let Err(e) = res.hook() {
        drop(res);
        CTX.with(|c| c.borrow_mut().take());
        let _ = ready.send(Err(e));
        return;
    }
    let id = unsafe { GetCurrentThreadId() };
    with_ctx(|c| {
        c.engine.wake_with(move || {
            // SAFETY: a plain call; it fails once the thread ended.
            unsafe { PostThreadMessageW(id, WM_FILES, 0, 0) };
        });
    });
    crate::lock(&AGAIN).thread = id;
    let _ = ready.send(Ok(id));
    log!("input capture started");
    let (session_wake, session_rx) = mpsc::channel::<()>();
    let capture_id = unsafe { GetCurrentThreadId() };
    let session = thread::Builder::new()
        .name("capture-session".into())
        .spawn(move || watch_session(capture_id, session_rx));
    let looker = match &session {
        Ok(_) => Looker::Thread(session_wake),
        Err(e) => {
            log!("cannot follow the session's lock each second: {e}");
            Looker::Here
        }
    };
    LOOKER.with(|l| *l.borrow_mut() = looker);

    let mut msg: MSG = unsafe { zeroed() };
    loop {
        let r = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if r == 0 || r == -1 || (msg.hwnd.is_null() && msg.message == WM_STOP) {
            break;
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        if msg.hwnd.is_null() && msg.message == WM_REHOOK {
            rehook_keyboard();
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_DRAG_UP {
            let_go_of_carried_drag();
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_FILES {
            warp(with_ctx(Ctx::files_told).flatten());
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_PRESS {
            put_press_again();
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_LONE_MODIFIER {
            put_nothing_key();
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_SINK {
            hand_on_sink_calls();
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_SESSION {
            bring_back_cursor();
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_VEIL {
            let remote = with_ctx(|c| c.engine.is_remote()) == Some(true);
            if msg.wParam == 1 && remote {
                show_veil(VEIL_AT.with(|v| v.get()));
            } else if !remote && CARRIED.get().to_put_in(false) != 0 {
                // It stays up for the button-up that is still to go in.
                CARRIED.set(CARRIED.get().anew());
                let_go_of_carried_drag();
            } else {
                hide_veil();
                if !remote {
                    CARRIED.set(Carried::NONE);
                }
            }
            continue;
        }
        unsafe { DispatchMessageW(&msg) };
    }

    // The hooks go first: no message is taken any more, and every mouse move
    // and key of the desktop would wait out LowLevelHooksTimeout for them.
    unhook();
    // The session thread ends, and no notification leads to a look any more.
    LOOKER.with(|l| *l.borrow_mut() = Looker::Nobody);
    // Then what is held on the client, before anything that may take long.
    let released = with_ctx(|c| {
        let was_remote = c.engine.is_remote();
        c.engine.release(&mut c.out);
        let to = c.flush();
        // Nothing swallows the release of a sink drag's button any more.
        c.sink_out.push(SinkCall::Stop);
        c.motion.status().set_cross_unseen(false);
        (was_remote, to)
    });
    // The loop is gone: the calls it was asked to hand on go now.
    hand_on_sink_calls();
    CTX.with(|c| c.borrow_mut().take());
    let (was_remote, to) = released.unwrap_or((false, None));
    // Before the helper is let go of: it puts the cursor there while a window
    // above this process's integrity level is in front.
    warp(to);
    let_go_of_helper();
    drop(res);
    // It may be waiting for the Terminal Services.
    if let Ok(t) = session {
        let _ = t.join();
    }
    if was_remote {
        log!("input capture stopped while remote, local input released");
    } else {
        log!("input capture stopped");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use windows_sys::Win32::UI::WindowsAndMessaging::PM_REMOVE;

    use super::*;

    #[test]
    fn the_users_place_is_not_where_a_button_is_put_in() {
        let at = || sink_spot().map(|s| (s.x, s.y));
        USER_MOVE.set((1, 2));
        let away = Away::to(USER_MOVE.get().0, (-70, 80));
        assert_eq!(at(), Some((-70, 80)));
        USER_MOVE.set((-71, 82));
        assert_eq!(at(), Some((-71, 82)));
        drop(away);
        assert_eq!(at(), cursor_pos());
    }

    #[test]
    fn an_absolute_move_lands_on_its_pixel() {
        for (from, to) in [(0, 1920), (-1920, 1280), (0, 3840), (0, 1366), (-7, 5)] {
            for p in from..to {
                let n = i64::from(normalized(p, from, to));
                assert!((0..=65535).contains(&n));
                let size = i64::from(to - from);
                assert_eq!(i64::from(from) + n * size / 65536, i64::from(p));
            }
            assert_eq!(normalized(to + 5, from, to), normalized(to - 1, from, to));
            assert_eq!(normalized(from - 5, from, to), 0);
        }
    }

    #[test]
    fn a_cursor_away_from_the_last_move_seen_moved_unseen() {
        let m = virtual_screen();
        let at = (m.left + 5, m.top + 5);
        assert!(!moved_unseen(at, None), "none seen yet");
        assert!(!moved_unseen(at, Some(at)));
        assert!(moved_unseen(at, Some((at.0 + 1, at.1))));
    }

    #[test]
    fn a_mouse_hook_that_sees_nothing_is_said_once_until_it_sees_again() {
        let mut told = false;
        let mut look = |lost, seen| tell_loss(&mut told, lost, seen);
        assert!(!look(false, true));
        assert!(look(true, false));
        // Put back each second, and the mouse at rest in between.
        assert!(!look(true, false) && !look(false, false) && !look(true, false));
        assert!(!look(false, true), "it sees again");
        assert!(look(true, false), "lost once more");
    }

    #[test]
    fn a_key_this_captures_other_hook_passed_on_is_not_taken_again() {
        let key = |time| KBDLLHOOKSTRUCT {
            vkCode: 0x41,
            scanCode: 0x1E,
            flags: 0,
            time,
            dwExtraInfo: 0,
        };
        let taken = std::cell::Cell::new(0);
        let take = |swallow| {
            taken.set(taken.get() + 1);
            swallow
        };
        // Passed on, it comes to the old hook behind the new one.
        let behind = || pass_key_once(&key(5), || take(true), || 7);
        assert_eq!(pass_key_once(&key(5), || take(false), behind), 7);
        assert_eq!(taken.get(), 1);
        // Another key that comes meanwhile is one of its own.
        let other = || pass_key_once(&key(6), || take(true), || 7);
        assert_eq!(pass_key_once(&key(5), || take(false), other), 1);
        assert_eq!(taken.get(), 3);
        // The same one again later too, as with a clock that stands.
        assert_eq!(pass_key_once(&key(5), || take(true), || 7), 1);
        assert_eq!(taken.get(), 4);
    }

    #[test]
    fn a_drag_is_over_as_windows_has_its_button_up_or_says_so_itself() {
        let (up, held, cannot_tell) = (Some(false), Some(true), None);
        for (down, over, state, ended) in [
            (2, false, up, true),
            (2, false, held, false),
            (2, false, cannot_tell, false),
            (2, true, cannot_tell, true),
            // Called off, and held still.
            (2, true, held, false),
            // Its press is yet to go in, and did not get through.
            (0, false, up, false),
            (0, true, up, true),
            (0, true, cannot_tell, true),
        ] {
            let said = drop_unseen(2, down, over, || state);
            assert_eq!(said, ended, "{down} {over} {state:?}");
        }
    }

    /// Needs a desktop that takes input; puts in keys that mean nothing.
    #[test]
    #[ignore]
    fn keys_that_wait_for_the_old_hook_are_handled_before_it_goes() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        const MARK: usize = 0x466C_6F31;
        const KEYS: u32 = 300;
        static SEEN: AtomicU32 = AtomicU32::new(0);
        static DONE: AtomicBool = AtomicBool::new(false);
        unsafe extern "system" fn count(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            if code == HC_ACTION as i32 && info.dwExtraInfo == MARK {
                SEEN.fetch_add(1, Ordering::SeqCst);
                return 1;
            }
            unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
        }
        let (ready, hooked) = mpsc::channel();
        let hooks = thread::spawn(move || {
            let module = unsafe { GetModuleHandleW(null()) };
            let mut now = null_mut();
            hook_again(count, null_mut(), module, |h| now = h);
            ready.send(!now.is_null()).unwrap();
            while !DONE.load(Ordering::SeqCst) {
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE) };
                // The next key comes now, and waits for the hook there is.
                thread::sleep(Duration::from_millis(3));
                hook_again(count, now, module, |h| now = h);
            }
            unsafe { UnhookWindowsHookEx(now) };
        });
        assert!(hooked.recv().unwrap(), "no hook");
        for n in 0..KEYS {
            let input = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_NOTHING,
                        wScan: 0,
                        dwFlags: if n % 2 == 0 { 0 } else { KEYEVENTF_KEYUP },
                        time: 0,
                        dwExtraInfo: MARK,
                    },
                },
            };
            let put = unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
            assert_eq!(put, 1, "no desktop that takes input");
            thread::sleep(Duration::from_micros(300));
        }
        DONE.store(true, Ordering::SeqCst);
        hooks.join().unwrap();
        assert_eq!(SEEN.load(Ordering::SeqCst), KEYS);
    }

    /// The input helper of a test: tells the server [`SAYS`] and notes whether
    /// it was asked for all of the input.
    static SAYS: AtomicBool = AtomicBool::new(false);
    static ASKED: AtomicBool = AtomicBool::new(false);
    /// The window of the server that said hello.
    static SERVER: AtomicUsize = AtomicUsize::new(0);
    const TOKEN: usize = 77;

    unsafe extern "system" fn helper_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            helper::HELLO => {
                let says = SAYS.load(Ordering::SeqCst) as WPARAM;
                unsafe { PostMessageW(wparam as HWND, helper::RAISED, says, TOKEN as LPARAM) };
                SERVER.store(wparam, Ordering::SeqCst);
            }
            // Kept: a hook that sees the mouse takes it back at once.
            helper::RELAY if lparam == Relay::All as isize => ASKED.store(true, Ordering::SeqCst),
            _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
        0
    }

    /// Runs the messages of this thread for `most`, or until the cursor went
    /// over; whether it did.
    fn over_within(most: Duration) -> bool {
        let until = Instant::now() + most;
        while Instant::now() < until && !ASKED.load(Ordering::SeqCst) {
            let mut msg: MSG = unsafe { zeroed() };
            while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                unsafe { DispatchMessageW(&msg) };
            }
            thread::sleep(Duration::from_millis(1));
        }
        ASKED.load(Ordering::SeqCst)
    }

    /// Longer than the server takes for a look.
    const SOME: Duration = Duration::from_millis(500);

    /// A capture that has a [`helper_proc`]. The cursor of its tests is put,
    /// which no hook sees, as when Windows moves it with a window above this
    /// process's integrity level in front.
    struct Helped {
        agent: HWND,
        capture: Option<Box<dyn Capture>>,
        live: Arc<layout::Live>,
        _alone: std::sync::MutexGuard<'static, ()>,
    }

    impl Helped {
        /// `says`: whether the helper says that there is such a window. The
        /// cursor is [`inside`], and no client is there yet.
        fn start(says: bool) -> Helped {
            static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
            init_process();
            SAYS.store(says, Ordering::SeqCst);
            ASKED.store(false, Ordering::SeqCst);
            SERVER.store(0, Ordering::SeqCst);
            let class = wide(helper::AGENT_CLASS);
            let module = unsafe { GetModuleHandleW(null()) };
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(helper_proc),
                hInstance: module,
                lpszClassName: class.as_ptr(),
                ..unsafe { zeroed() }
            };
            let agent = unsafe {
                RegisterClassExW(&wc);
                CreateWindowExW(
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
                    module,
                    null(),
                )
            };
            assert!(!agent.is_null());
            put(inside());
            let right = crate::Placement::unnamed(crate::Side::Right);
            let plan = Arc::new(layout::Plan::new(vec![right]).unwrap());
            let live = Arc::new(layout::Live::new(plan.len()));
            let (events, _) = mpsc::channel();
            let capture = start_capture(CaptureParams {
                engine: Engine::new(layout::Shared {
                    plan,
                    live: live.clone(),
                }),
                motion: MotionOut::start(Arc::default(), Arc::default()).unwrap(),
                events: events.clone(),
                sink: SinkSlot::default(),
                end: crate::CaptureEnd {
                    run: 3,
                    events,
                    why: None,
                },
                may_ask: false,
                drag: crate::drag::DragState::new(),
            })
            .unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            while SERVER.load(Ordering::SeqCst) == 0 {
                assert!(Instant::now() < until, "no hello");
                over_within(Duration::from_millis(10));
            }
            assert!(!over_within(SOME), "no client is there");
            Helped {
                agent,
                capture: Some(capture),
                live,
                _alone: alone,
            }
        }

        fn connect(&self) {
            self.live.set(
                0,
                Some(layout::Present {
                    id: 7,
                    size: crate::edge::Size { w: 800, h: 600 },
                    scale_pct: 100,
                    monitors: layout::Monitors::default(),
                }),
            );
        }
    }

    impl Drop for Helped {
        fn drop(&mut self) {
            if let Some(c) = self.capture.take() {
                c.stop();
            }
            unsafe { DestroyWindow(self.agent) };
        }
    }

    fn inside() -> (i32, i32) {
        let desk = virtual_screen();
        (desk.right - 200, desk.top + 300)
    }

    fn border() -> (i32, i32) {
        (virtual_screen().right - 1, inside().1)
    }

    /// As a program puts the cursor somewhere.
    fn put((x, y): (i32, i32)) {
        assert_ne!(unsafe { SetCursorPos(x, y) }, 0);
    }

    /// As the user moves it there, with a mark by which the server's mouse
    /// hook lets it by: as one it does not see.
    fn bring((x, y): (i32, i32)) {
        let desk = virtual_screen();
        let whole = |at: i32, from: i32, to: i32| {
            let last = to - from - 1;
            ((at - from) * 65535 + last / 2) / last
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: whole(x, desk.left, desk.right),
                    dy: whole(y, desk.top, desk.bottom),
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: INJECTED,
                },
            },
        };
        let put = unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
        assert_eq!(put, 1, "no desktop that takes input");
        assert_eq!(cursor_pos(), Some((x, y)));
    }

    /// Needs a desktop.
    #[test]
    #[ignore = "moves the cursor"]
    fn a_cursor_that_rested_at_the_border_goes_over_once_back_there() {
        // Seen away from it by the server's own looks, or gone and back
        // between two of them, when only the helper sees it.
        for quick in [false, true] {
            let h = Helped::start(true);
            bring(border());
            assert!(!over_within(SOME), "no client is there");
            h.connect();
            assert!(!over_within(SOME), "it rests");
            bring(inside());
            if !quick {
                assert!(!over_within(SOME), "it is not at the border");
            }
            bring(border());
            if quick {
                let (x, y) = border();
                let server = SERVER.load(Ordering::SeqCst) as HWND;
                unsafe { PostMessageW(server, helper::EDGE, TOKEN, helper::pack_xy(x, y)) };
            }
            let went = over_within(SOME);
            println!("quick {quick}: went over {went}");
            assert!(went, "quick: {quick}");
        }
    }

    /// The helper of a busy computer said that the task manager is in front
    /// 1.1 s after it was: the cursor stood at the border for that long.
    /// Needs a desktop.
    #[test]
    #[ignore = "moves the cursor"]
    fn the_cursor_goes_over_before_a_late_helper_says_what_is_in_front() {
        use windows_sys::Win32::UI::Accessibility::NotifyWinEvent;
        let h = Helped::start(false);
        h.connect();
        let another_in_front = || unsafe { NotifyWinEvent(EVENT_SYSTEM_FOREGROUND, h.agent, 0, 0) };
        put(border());
        assert!(!over_within(SOME), "a program put it there");
        another_in_front();
        assert!(!over_within(SOME), "it was there before the window");
        put(inside());
        over_within(Duration::from_millis(3500));
        put(border());
        assert!(!over_within(SOME), "the helper had its time");
        another_in_front();
        assert!(!over_within(SOME), "it was there before this one, too");
        // Back where the hook last saw it, and there again.
        bring(inside());
        assert!(!over_within(SOME), "it is not at the border");
        let at = Instant::now();
        bring(border());
        let went = over_within(SOME);
        println!("over: {went}, after {:?}", at.elapsed());
        assert!(went);
    }

    /// Neither before nor after the helper says what is in front. Needs a
    /// desktop.
    #[test]
    #[ignore = "moves the cursor"]
    fn a_cursor_a_program_put_at_the_border_does_not_go_over() {
        use windows_sys::Win32::UI::Accessibility::NotifyWinEvent;
        for says in [false, true] {
            let h = Helped::start(says);
            h.connect();
            for wait in [50, 500, 2500] {
                put(inside());
                assert!(!over_within(SOME), "it is not at the border");
                unsafe { NotifyWinEvent(EVENT_SYSTEM_FOREGROUND, h.agent, 0, 0) };
                over_within(Duration::from_millis(wait));
                put(border());
                assert!(
                    !over_within(SOME),
                    "says {says}, {wait} ms after the window"
                );
            }
            unsafe { NotifyWinEvent(EVENT_SYSTEM_FOREGROUND, h.agent, 0, 0) };
            bring(inside());
            assert!(!over_within(SOME), "it is not at the border");
            bring(border());
            assert!(over_within(SOME), "says {says}: the user moved it");
        }
    }

    /// Measured: the cursor went over at the right border with the mouse
    /// pushed on, and the hook got the up that ends the drag here at
    /// (1925, 292), 5 pixels past it. It was dropped, and the button stayed
    /// down on the server.
    #[test]
    #[ignore = "shows a window over the whole screen"]
    fn an_up_past_the_border_is_over_the_veil() {
        create_veil(unsafe { GetModuleHandleW(null()) });
        let m = monitor_at((0, 0)).unwrap();
        let desk = virtual_screen();
        show_veil(m);
        let y = m.top + 292;
        let up = |x: i32| {
            let mut info: MSLLHOOKSTRUCT = unsafe { zeroed() };
            info.pt = POINT { x, y };
            info.dwExtraInfo = INJECTED;
            let info = &raw const info;
            unsafe { mouse_hook(HC_ACTION as i32, WM_LBUTTONUP as WPARAM, info as LPARAM) }
        };
        let (inside, past) = (up(m.right - 1), up(desk.right + 5));
        hide_veil();
        let hidden = up(m.right - 1);
        unsafe { DestroyWindow(VEIL.with(|v| v.replace(null_mut()))) };
        assert_eq!((inside, past, hidden), (0, 0, 1));
    }

    #[test]
    fn the_up_of_a_carried_drag_is_put_in_until_it_went_through() {
        let left = 1 << BUTTON_LEFT;
        let c = Carried::NONE.over(left);
        assert_eq!(c.to_put_in(true), left);
        // Dropped by the hook: once more.
        assert_eq!(c.tried().to_put_in(true), left);
        // Let through: that was it, and the user's own up later is the
        // client's.
        let up = c.tried().went_up(BUTTON_LEFT);
        assert_eq!(up.to_put_in(true), 0);
        assert_eq!(up.let_go_by_user(BUTTON_LEFT).to_put_in(false), 0);
        assert_eq!(Carried::NONE.let_go_by_user(BUTTON_LEFT), Carried::NONE);
    }

    #[test]
    fn a_carried_button_let_go_on_the_client_goes_up_here_once_the_cursor_is_back() {
        let left = 1 << BUTTON_LEFT;
        let c = Carried::NONE.over(left | 1 << BUTTON_RIGHT).tried();
        // Still held as the cursor comes back: the user's own up comes here.
        assert_eq!(c.to_put_in(false), 0);
        let gone = c.let_go_by_user(BUTTON_LEFT);
        assert_eq!(gone.to_put_in(false), left);
        assert_eq!(gone.went_up(BUTTON_LEFT).to_put_in(false), 0);
        // Over to a client again before that.
        assert_eq!(gone.over(0).to_put_in(true), left);
    }

    #[test]
    fn moves_are_measured_from_the_last_position_else_the_anchor() {
        assert_eq!(
            measure_from((2559, 480), Some((2558, 480)), Some((1280, 720))),
            (2558, 480)
        );
        assert_eq!(
            measure_from((1290, 720), None, Some((1280, 720))),
            (1280, 720)
        );
        assert_eq!(measure_from((5, 6), None, None), (5, 6));
    }

    #[test]
    fn a_cursor_a_program_put_elsewhere_moved_no_mouse() {
        let last = (960, 540);
        assert!(!jumps((1000, 500), last), "the mouse");
        // Put at (140, 220), then moved 3 to the right.
        assert!(jumps((143, 220), last));
        assert_eq!(put_since(last, Some((140, 220))), (140, 220));
        // A quick mouse.
        assert!(jumps((1100, 540), last));
        assert_eq!(put_since(last, Some(last)), last);
        assert_eq!(put_since(last, None), last);
    }

    /// Measured: a file drag came back to the server at (1917, 420) while
    /// Windows had a move from the anchor on its way to the hook. It took the
    /// cursor to (900, 560), and the files were dropped on the desktop.
    #[test]
    fn a_move_worked_out_on_the_anchor_is_made_from_the_edge_once_back() {
        let (from, to) = ((960, 540), (1917, 420));
        assert_eq!(worked_out_before((900, 560), from, to), Some((1857, 440)));
        // The anchor lets the cursor wander.
        let from = (1150, 400);
        assert_eq!(worked_out_before((1090, 420), from, to), Some((1857, 440)));
        // Worked out from the edge.
        assert_eq!(worked_out_before((1857, 440), from, to), None);
        assert_eq!(worked_out_before(to, from, to), None);
    }
}
