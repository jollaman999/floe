//! Windows injector: `SendInput` on a thread of its own, and for motion on
//! the motion thread (see `DirectMotion`).
//!
//! The process is made Per-Monitor-V2 DPI aware so monitor rectangles and
//! the virtual desktop are physical pixels. The monitors are the screen
//! regions; their bounding box, the virtual desktop, is the size `Hello`
//! reports. Absolute moves are normalized against the virtual desktop
//! (`MOUSEEVENTF_VIRTUALDESK`), keys go as scan codes. The layout is read
//! again every `SCREEN_POLL`, so a monitor change reaches the server.
//!
//! Windows drops the input of the user's client while a window above the
//! user's integrity level is in front (UIPI), and `SendInput` does not say
//! so. Without the input helper, which injects there instead, the
//! user's client looks every `SCREEN_POLL` while the cursor is here and
//! sets `Status::set_input_dropped`.
//!
//! With a server that has the helper take all of this client's input
//! (`Msg::Helper`, see `turn`), the helper injects motion on the motion
//! thread too, each of its injecting threads on the desktop that gets the
//! input (see `windesk::follow`), and lets go of the keys and buttons the
//! other side left down as it takes the input over.
//!
//! The cursor stays where it crossed to another screen. The user's client
//! hides it there under a [`Cover`] until it comes back or this computer's
//! own mouse moves it.

use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::System::WindowsProgramming::QueryInterruptTimePrecise;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    self as km, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, MOUSEINPUT, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, HWND_TOPMOST, IsWindowVisible, KillTimer, LWA_ALPHA, MA_NOACTIVATE, MSG,
    PostThreadMessageW, RegisterClassExW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursor,
    SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, WM_APP, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_MOUSEACTIVATE, WM_QUIT, WM_RBUTTONDOWN, WM_SETCURSOR, WM_TIMER,
    WM_XBUTTONDOWN, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP, XBUTTON1, XBUTTON2,
};
use windows_sys::core::BOOL;

use proto::LatePress;
use proto::status::Status;

use crate::ClientError;
use crate::cliplink::ClipLink;
use crate::inject::{
    Cmd, CmdReceiver, Ignored, InputCost, Keep, MoveNow, Op, OwnFront, Picked, Pos, Rect, Screen,
    Shared, State, Steps, Tally, apply_turns, cmd_channel, coalesce, evdev_button,
};
use crate::late::Gate;
use crate::others::Others;
use crate::pass::pass;
use crate::session::{Event, InjectorHandle};
use crate::turn::{self, Sent};
use crate::winmap::{self, HeldNote, HeldPage, InFront, Input, LetGo, Repeating, Taken};

const SCREEN_POLL: Duration = Duration::from_secs(1);
const STATS_EVERY: Duration = Duration::from_secs(1);
/// How often the input helper looks for another input desktop.
const DESKTOP_POLL: Duration = Duration::from_millis(200);
/// How long the window that takes the press of a drag of files is waited for
/// (`Injector::press_for_drag`), and how often that is looked for.
const PRESS_WAIT: Duration = Duration::from_secs(10);
const PRESS_POLL: Duration = Duration::from_millis(10);
/// How long what is in front and under the cursor is taken to be there still
/// with no word of a change, while the cursor is here.
const SCENE_SURE: Duration = Duration::from_secs(1);
/// How often the input helper logs what it did with the input (see
/// [`Tally`]), while it got any.
const TALLY_EVERY: Duration = Duration::from_secs(2);
/// What one input costs `SendInput` before it is measured here: about a
/// third of a millisecond, as measured on Windows before.
const INPUT_COST: InputCost = InputCost::new(Duration::from_micros(350));
/// To the cover's thread: put the cover under the cursor (wparam 1), do so
/// again after [`COVER_AGAIN`] (2), or take it down (0).
const WM_COVER: u32 = WM_APP + 1;
/// The cursor the input helper moved here left: its last moves may go in
/// just after this side hears of it, and the cover follows them this much
/// later, in ms.
const COVER_AGAIN: u32 = 60;
/// The cover's timers: to follow the cursor ([`COVER_AGAIN`]), and to look
/// every [`COVER_WAITS`] ms whether the button it waits for is up.
const FOLLOW: WPARAM = 1;
const WAIT: WPARAM = 2;
const COVER_WAITS: u32 = 10;

const _: () = {
    assert!(winmap::MOUSEEVENTF_MOVE == km::MOUSEEVENTF_MOVE);
    assert!(winmap::MOUSEEVENTF_LEFTDOWN == km::MOUSEEVENTF_LEFTDOWN);
    assert!(winmap::MOUSEEVENTF_LEFTUP == km::MOUSEEVENTF_LEFTUP);
    assert!(winmap::MOUSEEVENTF_RIGHTDOWN == km::MOUSEEVENTF_RIGHTDOWN);
    assert!(winmap::MOUSEEVENTF_RIGHTUP == km::MOUSEEVENTF_RIGHTUP);
    assert!(winmap::MOUSEEVENTF_MIDDLEDOWN == km::MOUSEEVENTF_MIDDLEDOWN);
    assert!(winmap::MOUSEEVENTF_MIDDLEUP == km::MOUSEEVENTF_MIDDLEUP);
    assert!(winmap::MOUSEEVENTF_XDOWN == km::MOUSEEVENTF_XDOWN);
    assert!(winmap::MOUSEEVENTF_XUP == km::MOUSEEVENTF_XUP);
    assert!(winmap::MOUSEEVENTF_WHEEL == km::MOUSEEVENTF_WHEEL);
    assert!(winmap::MOUSEEVENTF_HWHEEL == km::MOUSEEVENTF_HWHEEL);
    assert!(winmap::MOUSEEVENTF_MOVE_NOCOALESCE == km::MOUSEEVENTF_MOVE_NOCOALESCE);
    assert!(winmap::MOUSEEVENTF_VIRTUALDESK == km::MOUSEEVENTF_VIRTUALDESK);
    assert!(winmap::MOUSEEVENTF_ABSOLUTE == km::MOUSEEVENTF_ABSOLUTE);
    assert!(winmap::XBUTTON1 == XBUTTON1 as u32);
    assert!(winmap::XBUTTON2 == XBUTTON2 as u32);
    assert!(winmap::KEYEVENTF_EXTENDEDKEY == km::KEYEVENTF_EXTENDEDKEY);
    assert!(winmap::KEYEVENTF_KEYUP == km::KEYEVENTF_KEYUP);
    assert!(winmap::KEYEVENTF_SCANCODE == km::KEYEVENTF_SCANCODE);
    assert!(winmap::VK_PAUSE == km::VK_PAUSE);
    assert!(winmap::VK_HANGUL == km::VK_HANGUL);
    assert!(winmap::VK_HANJA == km::VK_HANJA);
    assert!(winmap::VK_SNAPSHOT == km::VK_SNAPSHOT);
    assert!(winmap::VK_NUMLOCK == km::VK_NUMLOCK);
};

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Makes the process DPI aware, opens the clipboard and starts the injector
/// thread. The first screen layout is sent as [`Event::Screen`] before this
/// returns. The input helper (`agent`) opens no clipboard, and moves its
/// injecting threads to the input desktop. While the two sides take turns it
/// injects only on its own thread, and where the user's client cannot. It
/// notes what it holds down in `held` (see [`HeldNote`]).
pub(crate) fn start(
    events: Sender<Event>,
    status: Arc<Status>,
    agent: bool,
    held: Option<&'static HeldPage>,
) -> Result<(InjectorHandle, JoinHandle<()>), ClientError> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    // First of all: what is pressed here before that is not seen.
    let note = HeldNote::new(held);
    let others = note.left().and_then(Others::watch);
    let gate = agent.then(|| {
        let board = crate::board::make().inspect_err(|e| {
            log(format!(
                "cannot count what goes in for the user's Floe: {e}"
            ));
        });
        Gate::new(board.ok()).passed_on(held)
    });
    let layout = Layout::read().ok_or_else(|| ClientError::Injector("no monitor found".into()))?;
    log(format!("virtual desktop {}", layout.desk));
    let clip = if agent { None } else { join_clipboard() };
    let _ = events.send(Event::Screen(layout.screen.clone()));
    let (tx, rx) = cmd_channel();
    let cover = if agent { None } else { Cover::start() };
    log(match (agent, cover.is_some()) {
        (true, _) => "no cursor cover (the input helper)",
        (false, true) => "cursor cover made: it hides the cursor once it leaves",
        (false, false) => "no cursor cover",
    });
    let shared = Arc::new(Shared::new(
        Injector {
            state: Repeating::new(State::new(layout.screen.clone())),
            layout,
            events,
            status,
            moves: 0,
            coalesced: 0,
            stroke_in: 0,
            stroke_out: 0,
            stroke_shape: 0,
            stroke_short: 0,
            stats_at: Instant::now(),
            ignored_logged: Ignored::default(),
            unmapped: Vec::new(),
            inputs: Vec::new(),
            failing: false,
            failures: 0,
            paused: agent,
            agent,
            extra: if agent { proto::HELPER_INPUT } else { 0 },
            another_time: None,
            whole: false,
            whole_until_left: false,
            taking: false,
            taken: Taken::default(),
            to_press: None,
            not_pressed: String::new(),
            note,
            others,
            let_go: LetGo::default(),
            gate,
            front: InFront::new(held),
            scene: None,
            ago: 0,
            off: false,
            first_in: None,
            cost: INPUT_COST,
            steps: rx.steps(),
            turns: winmap::Turns::default(),
            places: Vec::new(),
            chosen: Vec::new(),
            records: Vec::new(),
            cover,
            tally: agent.then(Tally::default),
            last_put: None,
        },
        &rx,
    ));
    if agent {
        crate::windesk::watch_switches();
    }
    let direct = Some(shared.clone() as Arc<dyn crate::inject::DirectMotion>);
    let thread = thread::Builder::new()
        .name("inject".into())
        .spawn(move || {
            proto::prio::raise_current_thread("inject");
            let why = run(&shared, &rx, agent);
            let _ = shared.lock().events.send(Event::InjectorFailed(why));
        })?;
    Ok((
        InjectorHandle {
            cmds: tx,
            clip,
            direct,
        },
        thread,
    ))
}

/// Display scale in percent of the primary monitor (100 at 96 DPI).
fn scale_pct() -> u16 {
    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    let (mut dx, mut dy) = (96u32, 96u32);
    if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) } != 0 {
        return 100;
    }
    (dx * 100 / 96) as u16
}

/// The Windows clipboard; `None` (logged) when it cannot be opened.
fn join_clipboard() -> Option<Arc<ClipLink>> {
    let link = clip::windows::WinClipboard::new()
        .map_err(|e| e.to_string())
        .and_then(|cb| ClipLink::start(Box::new(cb)).map_err(|e| e.to_string()));
    match link {
        Ok(l) => Some(Arc::new(l)),
        Err(e) => {
            log(format!("clipboard not shared: {e}"));
            None
        }
    }
}

/// The monitors and the virtual desktop around them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Layout {
    screen: Screen,
    desk: Rect,
}

impl Layout {
    fn read() -> Option<Layout> {
        let mut monitors: Vec<Rect> = Vec::new();
        unsafe {
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                Some(add_monitor),
                &mut monitors as *mut Vec<Rect> as LPARAM,
            );
        }
        let screen = Screen::new(monitors)?.with_scale_pct(scale_pct());
        let (x, y, w, h) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        let desk = Rect {
            x,
            y,
            w: u32::try_from(w).ok().filter(|w| *w > 0)?,
            h: u32::try_from(h).ok().filter(|h| *h > 0)?,
        };
        if desk != screen.bounds() {
            log(format!(
                "virtual desktop {desk} is not the monitors' bounding box {}",
                screen.bounds()
            ));
        }
        Some(Layout { screen, desk })
    }
}

unsafe extern "system" fn add_monitor(_: HMONITOR, _: HDC, r: *mut RECT, data: LPARAM) -> BOOL {
    let monitors = unsafe { &mut *(data as *mut Vec<Rect>) };
    let r = unsafe { &*r };
    if let (Ok(w), Ok(h)) = (
        u32::try_from(r.right - r.left),
        u32::try_from(r.bottom - r.top),
    ) {
        monitors.push(Rect {
            x: r.left,
            y: r.top,
            w,
            h,
        });
    }
    1
}

/// `extra`: what tells a mouse input of the input helper from others (see
/// [`crate::stray`]).
fn to_win(i: &Input, extra: usize) -> INPUT {
    match *i {
        Input::Mouse {
            dx,
            dy,
            data,
            flags,
        } => INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: extra,
                },
            },
        },
        Input::Key { vk, scan, flags } => INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    }
}

/// Has `record` go in as one made at `time`, as [`tick`] has it.
fn made_at(record: &mut INPUT, time: u32) {
    match record.r#type {
        INPUT_MOUSE => record.Anonymous.mi.time = time,
        _ => record.Anonymous.ki.time = time,
    }
}

struct Injector {
    state: Repeating,
    layout: Layout,
    events: Sender<Event>,
    status: Arc<Status>,
    moves: u64,
    coalesced: u64,
    /// Positions that came at once while a button was held, and of them
    /// those put in (see [`MoveNow::path_now`]), since the last stats.
    stroke_in: u64,
    stroke_out: u64,
    /// Of those put in, the ones picked to keep a stroke's shape where not
    /// every one fit, and how many times the shape took more than fit (see
    /// [`crate::inject::pick`]).
    stroke_shape: u64,
    stroke_short: u64,
    stats_at: Instant,
    ignored_logged: Ignored,
    /// Key codes and buttons already logged as having no Windows mapping.
    unmapped: Vec<String>,
    /// Kept from motion to motion, so a motion allocates nothing.
    inputs: Vec<Input>,
    /// The last `SendInput` failed; the next success is logged.
    failing: bool,
    failures: u64,
    /// Nothing is pressed, only what was is let go (see
    /// `Repeating::handle_paused`): the input helper's thread is on
    /// the user's desktop with no window above the user's integrity level in
    /// front, which is the user's client's.
    paused: bool,
    /// This is the input helper.
    agent: bool,
    /// See [`to_win`].
    extra: usize,
    /// See [`winmap::another_time`]: for what goes in now.
    another_time: Option<u32>,
    /// The server has the input helper take all of this client's input
    /// ([`Cmd::Helped`]); ended while the input is here, it goes on until
    /// that leaves (`whole_until_left`).
    whole: bool,
    whole_until_left: bool,
    /// The input comes from the client's other connection with the next
    /// `Enter`.
    taking: bool,
    /// The keys and buttons that side had.
    taken: Taken,
    /// The input helper: a button the user's Floe is to press for a drag of
    /// files, and until when that is waited for ([`Injector::press_for_drag`]).
    to_press: Option<(u32, Instant)>,
    /// Why it was not pressed yet, as the log said last.
    not_pressed: String,
    /// What the input helper holds down, for the next one.
    note: HeldNote,
    /// Looks at what others press while the helper before left something
    /// down.
    others: Option<Others>,
    /// What the helper before left down and was let go of here.
    let_go: LetGo,
    /// The input helper: counts the keys and buttons it puts in.
    gate: Option<Gate>,
    /// The input helper: what is in front there.
    front: InFront,
    /// By what that was looked at last ([`Injector::look_front_again`]).
    scene: Option<(crate::windesk::Scene, Instant)>,
    /// See [`Cmd::Ago`].
    ago: u32,
    /// See [`winmap::only_for_front`].
    off: bool,
    /// Since when, and after what, the first input that goes in is waited
    /// for, for the debug log.
    first_in: Option<(Instant, &'static str)>,
    /// What one input takes `SendInput` here, averaged as it goes.
    cost: InputCost,
    /// Told of each `SendInput`.
    steps: Steps,
    /// Picks the moves of a stroke that go in as messages of their own.
    turns: winmap::Turns,
    /// Kept from path to path, so a path allocates only when it is longer.
    places: Vec<Pos>,
    chosen: Vec<(usize, bool)>,
    records: Vec<INPUT>,
    /// Hides the cursor while it is away (the user's client only).
    cover: Option<Cover>,
    /// What the input helper did with the input since it last logged it.
    tally: Option<Tally>,
    /// Where the last absolute move put the cursor, in physical pixels.
    last_put: Option<(i32, i32)>,
}

/// The `inject` thread: runs until the connection side goes away; returns
/// why. For the input helper (`agent`), the thread goes where the
/// input goes, every [`DESKTOP_POLL`] and at once when the turn changed
/// ([`Cmd::Turn`]), before the input that came after the change: off the
/// desktop that gets the input, `SendInput` reaches nothing. The monitors,
/// and whether input is dropped, are looked at after the input that came
/// (see [`pass`]).
fn run(shared: &Shared<Injector>, rx: &CmdReceiver, agent: bool) -> String {
    let mut batch = Vec::new();
    let mut screen_at = Instant::now();
    let mut desk_at: Option<Instant> = None;
    let mut tally_at = Instant::now();
    // The last read found no monitor; logged once until one is found.
    let mut monitorless = false;
    loop {
        if agent && desk_at.is_none_or(|at| at.elapsed() >= DESKTOP_POLL) {
            follow_input(shared);
            desk_at = Some(Instant::now());
        }
        if agent && tally_at.elapsed() >= TALLY_EVERY {
            log_tally(shared, tally_at.elapsed());
            tally_at = Instant::now();
        }
        // Until the monitors are due: input that comes later than that finds
        // them read again.
        let mut wait = SCREEN_POLL.saturating_sub(screen_at.elapsed());
        if agent {
            wait = wait.min(DESKTOP_POLL);
        }
        let due = {
            let inj = shared.lock();
            if inj.to_press.is_some() {
                wait = wait.min(PRESS_POLL);
            }
            [inj.taken.look_at(), inj.state.state.lost()]
        };
        for at in due.into_iter().flatten() {
            wait = wait.min(at.saturating_duration_since(Instant::now()));
        }
        let apply = |batch: &mut Vec<Cmd>| {
            let received = batch.len();
            let since = Instant::now();
            rx.drop_stale(batch);
            apply_turns(
                batch,
                |cmds| {
                    let mut inj = shared.lock();
                    rx.drop_overdue(cmds, since);
                    inj.apply(cmds, since);
                },
                || {
                    if agent {
                        follow_input(shared);
                        desk_at = Some(Instant::now());
                    }
                },
            );
            rx.applied(received);
        };
        let look = || {
            if screen_at.elapsed() < SCREEN_POLL {
                return;
            }
            // Read without the lock, so the motion thread does not wait.
            match Layout::read() {
                Some(layout) => {
                    if monitorless {
                        log("monitors found again");
                        monitorless = false;
                    }
                    shared.lock().check_layout(layout);
                }
                None if !monitorless => {
                    log("no monitor found: keeping the last layout");
                    monitorless = true;
                }
                None => {}
            }
            if !agent {
                let (entered, status) = {
                    let inj = shared.lock();
                    (inj.state.state.entered(), inj.status.clone())
                };
                check_dropped(&status, entered);
            }
            screen_at = Instant::now();
        };
        let on = pass(rx, &mut batch, wait, apply, look);
        let mut inj = shared.lock();
        inj.let_go_of_lost(!on);
        if !on {
            return "stopped".into();
        }
        inj.let_go_of_leftovers();
        inj.press_for_drag();
        inj.let_go_of_the_last_helpers();
        inj.log_stats();
    }
}

/// The input helper: moves the injecting thread (the caller) where the
/// input goes, and injects there while the helper takes all of the client's
/// input, or on the helper's turn (see `windesk::follow_injects`).
fn follow_input(shared: &Shared<Injector>) {
    let on = crate::windesk::follow();
    let whole = shared.lock().whole;
    let injects = on && (whole || crate::windesk::follow_injects());
    let mut inj = shared.lock();
    if crate::windesk::follow_moved() {
        inj.on_another_desktop();
    }
    if on {
        inj.look_front_again();
    }
    inj.pause(!injects);
}

/// The input helper: what it did with the input since it last said so, if
/// anything, with the desktop its injecting thread (the caller) is on, the
/// one that gets the input, and where the cursor is against where the last
/// move put it.
fn log_tally(shared: &Shared<Injector>, over: Duration) {
    let (tally, paused, last_put) = {
        let mut inj = shared.lock();
        let Some(t) = inj.tally.as_mut() else {
            return;
        };
        if t.quiet() {
            return;
        }
        let tally = std::mem::take(t);
        (tally, inj.paused, inj.last_put)
    };
    let mut at = POINT { x: 0, y: 0 };
    let cursor = if unsafe { GetCursorPos(&mut at) } != 0 {
        format!("({}, {})", at.x, at.y)
    } else {
        format!("not readable ({})", std::io::Error::last_os_error())
    };
    log(format!(
        "helper input in {:.1} s: {}; {}; thread {} on the desktop {:?}, input desktop {:?}; \
         cursor at {cursor}, last put at {last_put:?}",
        over.as_secs_f32(),
        tally.line(),
        if paused { "not its turn" } else { "its turn" },
        unsafe { GetCurrentThreadId() },
        crate::windesk::thread_desktop().unwrap_or_default(),
        crate::windesk::input_desktop().unwrap_or_default(),
    ));
}

/// The user's client: whether the input injected while the cursor is here
/// (`entered`) is dropped, see the module documentation. Looked at without
/// the injector's lock; logs each change.
fn check_dropped(status: &Status, entered: bool) {
    let dropped = entered && crate::windesk::input_raised() && !crate::windesk::service_running();
    if dropped == status.input_dropped() {
        return;
    }
    if dropped {
        log(
            "a window above the user's integrity level is in front or under the cursor: Windows \
             drops the input injected here (the input helper, which could inject there, is \
             off)",
        );
    } else {
        log("the input injected here is no longer dropped (the window or the cursor left)");
    }
    status.set_input_dropped(dropped);
}

impl Injector {
    /// Injects no more (`paused`) or again; logs a change. The input that
    /// comes as it does is taken over from the other side.
    fn pause(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        let desktop = crate::windesk::follow_desktop();
        log(if paused {
            format!("not the helper's turn any more: not injecting on the desktop {desktop:?}")
        } else {
            format!("the helper's turn: injecting on the desktop {desktop:?}")
        });
        self.paused = paused;
        self.taking |= !paused;
    }

    /// [`Injector::look_front`] now and then: only when it may have changed, or
    /// was looked long ago with the cursor here. It counts as looked all the
    /// same, for how long this helper was held up.
    fn look_front_again(&mut self) {
        let tick = tick();
        let (scene, now) = (crate::windesk::scene(), Instant::now());
        let here = self.state.state.entered();
        let same = self.scene.is_some_and(|(s, at)| {
            scene == Some(s) && (!here || now.saturating_duration_since(at) < SCENE_SURE)
        });
        if same && self.front.looked(front_time()) {
            self.front.ticked(tick);
            return;
        }
        self.scene = scene.map(|s| (s, now));
        self.look_front(true);
    }

    /// The input helper: looks what is in front on the calling thread's
    /// desktop, the one that gets the input, and with `under` what is under
    /// the cursor there, which is else taken to be as it was.
    fn look_front(&mut self, under: bool) {
        let tick = tick();
        let under = match under {
            true => crate::windesk::helper_under(),
            false => self.front.last(winmap::UNDER),
        };
        let now = front_time();
        let held = self.front.held_up(now);
        self.front
            .look([crate::windesk::helper_front(), under], now);
        self.front.ticked(tick);
        // Only then is it asked for, as that waits for another thread.
        if held.is_some_and(|(at, was)| crate::windesk::other_came(at, was)) {
            self.front.other_came();
        }
    }

    /// The input helper that takes all of the client's input: moves the
    /// calling thread to the input desktop if that switched; whether it is
    /// on it. Asks the system nothing otherwise.
    fn on_input_desktop(&mut self) -> bool {
        let on = crate::windesk::follow_heard();
        if crate::windesk::follow_moved() {
            self.on_another_desktop();
        }
        on
    }

    /// The input goes to another desktop now: the cursor is not taken to be
    /// where it was put.
    fn on_another_desktop(&mut self) {
        self.state.state.forget_position();
        if self.others.take().is_some() {
            self.others = self.note.left().and_then(Others::watch);
        }
        self.first_in = Some((
            crate::windesk::switched_at().unwrap_or_else(Instant::now),
            "the input desktop switched",
        ));
    }

    /// What `c` changes of who has the input, before it is applied.
    fn note(&mut self, c: Cmd) {
        match c {
            Cmd::Helped(true) => {
                if !self.agent {
                    // While there is a helper that has it.
                    crate::board::open();
                }
                self.whole = true;
                self.whole_until_left = false;
            }
            Cmd::Helped(false) => {
                self.whole_until_left = self.whole && self.state.state.entered();
                self.whole = self.whole_until_left;
            }
            Cmd::Beside { here: true } if self.agent => self.taking = true,
            Cmd::Enter { .. } if self.taking || (self.whole && !self.agent) => {
                self.taking = false;
                self.first_in = Some((Instant::now(), "the input came from the other side"));
            }
            _ => {}
        }
    }

    /// Lets go of what a lost connection left down, once that is due or as
    /// this side stops; forgets it once the user's Floe has it. The server
    /// may take long to say so: not before the new connection's first motion.
    fn let_go_of_lost(&mut self, stops: bool) {
        let now = Instant::now();
        if self.state.state.lost().is_some()
            && self.gate.as_mut().is_some_and(Gate::has_user_taken_over)
        {
            self.apply(&mut vec![Cmd::Kept], now);
            return;
        }
        if self.state.state.lost().is_some_and(|at| stops || at <= now) {
            log(
                "the connection was lost, and nothing says that the user's Floe has what is held: letting go of it",
            );
            self.apply(&mut vec![Cmd::Disconnected], now);
        }
    }

    /// The other side had `code`, still `held` or not: see
    /// [`winmap::Taken::take`]. Nothing tells what is down from another
    /// desktop than the one that has the input.
    fn takes(&mut self, code: u32, held: bool) {
        let down = self.paused || (self.agent && !self.on_input_desktop()) || code_down(code);
        let now = Instant::now();
        self.taken.take(code, held, down, now);
        // Windows drops what the user's Floe puts in then: a drop is not to
        // wait, and land where the cursor is by then.
        if !held && self.agent && crate::windesk::front_raised() {
            self.taken.now(now);
        }
        let button = winmap::is_button(code);
        self.to_press = (held && !down && self.agent && button).then(|| (code, now + PRESS_WAIT));
        self.not_pressed.clear();
    }

    /// The press of a drag of files that the user's Floe cannot put in, as
    /// Windows drops it with a window above the user's integrity level in
    /// front, wherever the cursor is: put in here, on the window with which
    /// that Floe waits for it and nowhere else. The server says which is held
    /// ([`Cmd::HoldsButton`]); nothing that the user's Floe says counts.
    fn press_for_drag(&mut self) {
        let Some((code, until)) = self.to_press else {
            return;
        };
        if Instant::now() >= until || !self.state.state.pressed().any(|c| c == code) {
            self.to_press = None;
            return;
        }
        if self.paused || !self.on_input_desktop() {
            return;
        }
        if code_down(code) {
            self.to_press = None;
            return;
        }
        if !crate::windesk::front_raised() {
            return;
        }
        if let Err(why) = crate::windesk::on_drag_grip() {
            if self.not_pressed != why {
                log(&format!(
                    "no press yet for the file drag of the user's Floe: {why}"
                ));
                self.not_pressed = why;
            }
            return;
        }
        self.to_press = None;
        log("pressing for the file drag of the user's Floe, which Windows lets press nothing now");
        let mut inputs = Vec::new();
        let op = Op::Button { code, down: true };
        winmap::inputs_of(&op, &self.layout.desk, &mut inputs);
        let records = self.records(&inputs);
        self.send(&records);
    }

    /// See [`winmap::leftovers`].
    fn leftovers(&self, taken: &[(u32, bool)]) -> Vec<Input> {
        let held = self.state.state.pressed().collect();
        winmap::leftovers(taken, &held, vk_of, vk_down)
    }

    /// The release of what `c` presses that the other side did not get in:
    /// pressed again before that is looked at, it would be one press.
    fn release_before(&mut self, c: Cmd) -> Option<Op> {
        let (code, op) = match c {
            Cmd::Key { code, down: true } => (code, Op::Key { code, down: false }),
            Cmd::Button { button, down: true } => {
                let code = evdev_button(button)?;
                (code, Op::Button { code, down: false })
            }
            _ => return None,
        };
        let left = self.taken.pressed(code) && !self.leftovers(&[(code, false)]).is_empty();
        left.then_some(op)
    }

    /// Puts right the keys and buttons the other side had, once that is due
    /// and this side injects.
    fn let_go_of_leftovers(&mut self) {
        let now = Instant::now();
        if self.taken.look_at().is_none_or(|at| now < at) {
            return;
        }
        if self.paused || (self.agent && !self.on_input_desktop()) {
            self.taken.again(now);
            return;
        }
        let taken = self.taken.all();
        let inputs = self.leftovers(&taken);
        if inputs.is_empty() {
            return;
        }
        log(format!(
            "putting right {} key(s) and button(s) the other side left up or down",
            inputs.len()
        ));
        let records = self.records(&inputs);
        self.send(&records);
    }

    /// Lets go of what the helper before this one was ended with, once the
    /// server said that nobody has it and this side injects.
    fn let_go_of_the_last_helpers(&mut self) {
        if self.others.is_some() && !self.note.left().is_some_and(|l| winmap::lock(&l).any()) {
            self.others = None;
        }
        if !self.note.due() || self.paused || !self.on_input_desktop() {
            return;
        }
        let last = last_input();
        if let Some(others) = &self.others {
            others.catch_up();
        }
        let left = self.note.let_go(last);
        self.others = None;
        self.let_go = LetGo::new(left.iter().map(|&(code, _)| code).filter(|&c| code_down(c)));
        let (buttons, keys) = winmap::in_turn(left);
        let (buttons, keys) = (self.leftovers(&buttons), self.leftovers(&keys));
        log(format!(
            "the helper before this one was ended as it held something: letting go of {}",
            buttons.len() + keys.len()
        ));
        if buttons.is_empty() && keys.is_empty() {
            self.note.holds(self.state.state.pressed());
            return;
        }
        let mut waits = !buttons.is_empty() && !keys.is_empty();
        for inputs in [buttons, keys].iter().filter(|i| !i.is_empty()) {
            let records = self.records(inputs);
            self.send(&records);
            if std::mem::take(&mut waits) {
                thread::sleep(winmap::DROP_TAKES);
            }
        }
    }

    fn check_layout(&mut self, layout: Layout) {
        if layout == self.layout {
            return;
        }
        log(format!(
            "monitors changed: {} (virtual desktop {})",
            layout.screen, layout.desk
        ));
        if *self.state.state.screen() != layout.screen {
            self.state.state.set_screen(layout.screen.clone());
            let _ = self.events.send(Event::Screen(layout.screen.clone()));
        }
        self.layout = layout;
    }

    /// Puts `batch` in, taken off the queue at `since`. The input helper
    /// counts the keys, buttons and wheel turns of it, or leaves them out, with
    /// the moves, once the user's Floe has the input instead (see
    /// [`crate::late`]).
    fn apply(&mut self, batch: &mut Vec<Cmd>, since: Instant) {
        if self.gate.is_none() {
            return self.apply_all(batch, since);
        }
        loop {
            // Up to where the count starts or ends.
            let ends = |c: &Cmd| {
                matches!(
                    c,
                    Cmd::Word { .. }
                        | Cmd::Enter { .. }
                        | Cmd::Leave
                        | Cmd::Kept
                        | Cmd::Disconnected
                        | Cmd::Lost
                )
            };
            let end = batch.iter().position(ends);
            // Or up to a button or a wheel turn that is looked at once the
            // cursor is where it was made.
            let catching = self.front.catches_up();
            let judged = winmap::judged_at(batch, self.ago, catching);
            let judged = judged.filter(|at| end.is_none_or(|end| *at < end));
            let rest = judged.or(end.map(|at| at + 1));
            let rest = rest.map(|at| batch.split_off(at));
            let count = |f: fn(&Cmd) -> bool| batch.iter().filter(|c| f(c)).count() as u64;
            let keys = count(|c| matches!(c, Cmd::Key { .. }));
            // With the wheel turns, which go where the buttons do.
            let buttons = count(|c| matches!(c, Cmd::Button { .. } | Cmd::Wheel { .. }));
            let n = keys + buttons;
            let under = buttons != 0;
            let on = (n != 0 || under) && self.on_input_desktop();
            if on {
                self.look_front(under);
            }
            // The count is told where the user's Floe could put them in:
            // keys by the window in front, buttons and the wheel by the one
            // under the cursor.
            let own = |which| self.front.own(which);
            let shown = on
                && n != 0
                && (keys == 0 || own(winmap::FRONT))
                && (buttons == 0 || own(winmap::UNDER));
            let gate = self.gate.get_or_insert_default();
            let goes = if n == 0 {
                !gate.closed()
            } else {
                // A wheel turn leaves nothing behind but that there was input.
                let wheel = batch.iter().any(|c| matches!(c, Cmd::Wheel { .. }));
                let last = (wheel && shown && gate.counts()).then(last_input).flatten();
                gate.comes_after(last);
                self.another_time = last.and_then(|last| winmap::another_time(tick(), last));
                gate.goes(n, shown)
            };
            if gate.counts() {
                self.state.state.is_counted();
            }
            if !goes {
                batch.retain(|c| {
                    !matches!(
                        c,
                        Cmd::Key { .. } | Cmd::Button { .. } | Cmd::Wheel { .. } | Cmd::Motion(_)
                    )
                });
            }
            winmap::only_for_front(
                batch,
                &mut self.front,
                self.ago,
                &mut self.off,
                front_time(),
            );
            // Not how much: it may have been typed on a UAC prompt.
            if self.front.left_out() {
                log(
                    "the input helper was held up, and another window or desktop was in front \
                     meanwhile: what was typed then goes in nowhere",
                );
            }
            self.apply_all(batch, since);
            self.another_time = None;
            let gate = self.gate.get_or_insert_default();
            if goes && n != 0 {
                gate.went(n, shown);
            }
            let Some(rest) = rest else {
                return;
            };
            match batch.last() {
                _ if judged.is_some() => {}
                Some(&Cmd::Word { word, sent, on }) => match on {
                    true => gate.goes_on(word, sent),
                    false => gate.stamp(word, sent),
                },
                _ => gate.leaves(),
            }
            *batch = rest;
            if batch.is_empty() {
                return;
            }
        }
    }

    fn apply_all(&mut self, batch: &mut Vec<Cmd>, since: Instant) {
        if self.agent && self.whole {
            let on = self.on_input_desktop();
            self.pause(!on);
        }
        let mut had = winmap::Had::of(batch);
        if let Some(first) = &had.first {
            // Looked at now: once the input left, what this side holds does
            // not tell any more what is to stay down.
            for &(code, held) in first {
                self.takes(code, held);
            }
            self.taken.leaves(Instant::now());
            self.let_go_of_leftovers();
            self.taken.all();
        }
        for c in batch.iter() {
            let was = self.note.due();
            self.note.hears(c);
            if !was && self.note.due() {
                break;
            }
        }
        self.let_go_of_the_last_helpers();
        if let Some(t) = &mut self.tally {
            for c in batch.iter() {
                t.received(c, self.paused);
            }
        }
        self.coalesced += coalesce(batch, &self.state.state, self.cost.keep_shape()) as u64;
        crate::late::join_turns(batch);
        let mut ops = Vec::new();
        // The ops of those made a while ago, and when.
        let mut made = Vec::new();
        let held = self.state.state.held().count_ones();
        let was = self.state.state.entered();
        let was_away = self.state.state.away();
        for c in batch.iter() {
            if let Cmd::Ago(ms) = *c {
                self.ago = ms;
            }
            let first = ops.len();
            self.note.hears(c);
            self.note(*c);
            if let Some((code, held)) = had.next(c) {
                self.takes(code, held);
            }
            if !self.paused {
                ops.extend(self.release_before(*c));
            }
            self.let_go
                .handles(&mut self.state, *c, self.paused, code_down, &mut ops);
            if self.ago != 0 && ops.len() > first {
                let at = tick().wrapping_sub(self.ago).max(1);
                made.push((first..ops.len(), at));
            }
            if self.whole_until_left && !self.state.state.entered() {
                self.whole = false;
                self.whole_until_left = false;
            }
        }
        let st = &self.state.state;
        if st.away() != was_away
            && let Some(cover) = &self.cover
        {
            cover.put(st.away(), batch.contains(&Cmd::Beside { here: false }));
        }
        if was && !st.entered() && st.ignored != self.ignored_logged {
            log(format!(
                "ignored so far: {:?}, repeats passed on {}",
                st.ignored, self.state.repeats
            ));
            self.ignored_logged = st.ignored;
        }
        let mut apart = Vec::new();
        self.turns
            .among(&ops, held, self.last_put, Instant::now(), &mut apart);
        let mut inputs = Vec::with_capacity(ops.len());
        let mut times = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            let first = inputs.len();
            if let Op::MoveTo { x, y } = *op {
                self.moves += 1;
                self.status.count_motion();
                self.last_put = Some((x as i32, y as i32));
                if let Some(t) = &mut self.tally {
                    t.moves_out += 1;
                }
            }
            if !winmap::inputs_of(op, &self.layout.desk, &mut inputs) {
                let what = match *op {
                    Op::Key { code, .. } => format!("key {code}"),
                    Op::Button { code, .. } => format!("button {code:#x}"),
                    _ => format!("{op:?}"),
                };
                if !self.unmapped.contains(&what) {
                    log(format!("no Windows mapping for {what}, dropping it"));
                    self.unmapped.push(what);
                }
            }
            if apart.binary_search(&i).is_ok() {
                for input in &mut inputs[first..] {
                    *input = winmap::uncoalesced(*input);
                }
            }
            if let Some((_, at)) = made.iter().find(|(ops, _)| ops.contains(&i)) {
                times.push((first..inputs.len(), *at));
                // The helper these were to go in at may get on by now: a move
                // it was at comes between two inputs of one `SendInput` too.
                if let (Op::Button { .. }, Some(at)) = (op, self.last_put) {
                    for input in &mut inputs[first..] {
                        *input = winmap::placed(*input, at, &self.layout.desk);
                    }
                }
            }
        }
        if self.agent
            && let [Op::MoveTo { x, y }] = ops[..]
            && winmap::BUTTONS.iter().any(|&(code, _)| code_down(code))
            && crate::windesk::cursor() == Some((x as i32, y as i32))
        {
            // The input comes here in the middle of a drag, which is there
            // already. A window that gets in front right now would not, with
            // input of another program in between. The next helper is to know
            // all the same that what came before this was looked at, or it
            // leaves the button down.
            inputs.clear();
            self.note
                .puts(self.state.state.pressed(), tick(), last_input);
        }
        if inputs.is_empty() {
            self.note.holds(self.state.state.pressed());
            return;
        }
        let mut records = self.records(&inputs);
        if let Some(at) = self.another_time {
            records.iter_mut().for_each(|r| made_at(r, at));
        }
        for (some, at) in times {
            records[some].iter_mut().for_each(|r| made_at(r, at));
        }
        self.send(&records);
        self.state.state.went_in(batch, since);
    }

    fn records(&self, inputs: &[Input]) -> Vec<INPUT> {
        inputs.iter().map(|i| to_win(i, self.extra)).collect()
    }

    /// `SendInput`, logging when it starts and stops failing. For the input
    /// helper that takes all of the client's input, what the system did not
    /// take as the input desktop switched goes in on the one it switched to.
    fn send(&mut self, records: &[INPUT]) {
        self.note
            .puts(self.state.state.pressed(), tick(), last_input);
        let switches = crate::windesk::switches();
        let cost = &mut self.cost;
        let mut sent = self.steps.put(records.len(), *cost, |piece| {
            let started = Instant::now();
            let sent = send_input(&records[piece.clone()]);
            cost.measured_call(started.elapsed(), piece.len());
            sent
        });
        if self.agent && self.whole {
            match turn::sent(switches, crate::windesk::switches(), sent, records.len()) {
                Sent::In => {}
                Sent::Doubtful => {
                    self.on_input_desktop();
                }
                Sent::Short => {
                    let on = crate::windesk::follow();
                    if crate::windesk::follow_moved() {
                        self.on_another_desktop();
                        if on {
                            sent += send_input(&records[sent..]);
                        }
                    }
                }
            }
        }
        self.note.went_in(self.state.state.pressed(), tick());
        if let Some(t) = &mut self.tally {
            t.sent(sent, records.len());
        }
        if sent == records.len() {
            if let Some((since, what)) = self.first_in.take()
                && proto::status::verbose()
            {
                log(format!(
                    "first input in {:.1} ms after {what}",
                    since.elapsed().as_secs_f64() * 1000.0
                ));
            }
            if self.failing {
                log("SendInput works again");
                self.failing = false;
            }
            return;
        }
        self.failures += 1;
        self.state.state.forget_position();
        if !self.failing {
            log(format!(
                "SendInput took {sent} of {} inputs: {} (another desktop such as \
                 the lock screen or a UAC prompt is active, or a higher integrity \
                 window has the focus)",
                records.len(),
                std::io::Error::last_os_error()
            ));
            self.failing = true;
        }
    }

    fn log_stats(&mut self) {
        let elapsed = self.stats_at.elapsed();
        if elapsed < STATS_EVERY {
            return;
        }
        if self.moves > 0 && proto::status::verbose() {
            let (alone, more) = self.cost.micros();
            let keep = self.cost.keep_shape();
            log(format!(
                "injected {}/s absolute moves (coalesced {}, failed batches {}); SendInput \
                 {alone:.0} µs alone, {more:.0} µs each input more, up to {} positions at once \
                 with a button held, or {} picked to keep the shape; of {} positions that came \
                 at once with one held, {} went in, {} of them picked to keep the shape \
                 ({} times it took more)",
                (self.moves as f64 / elapsed.as_secs_f64()).round(),
                self.coalesced,
                self.failures,
                keep.all,
                keep.most,
                self.stroke_in,
                self.stroke_out,
                self.stroke_shape,
                self.stroke_short,
            ));
        }
        self.moves = 0;
        self.coalesced = 0;
        self.stroke_in = 0;
        self.stroke_out = 0;
        self.stroke_shape = 0;
        self.stroke_short = 0;
        self.failures = 0;
        self.stats_at = Instant::now();
    }
}

/// The time `GetLastInputInfo` has of an input put in now.
fn tick() -> u32 {
    // SAFETY: a plain call, which reads memory of this process.
    unsafe { GetTickCount() }
}

/// The time for [`InFront`]: [`tick`] goes on by 15 ms at once, and a key pressed
/// right after a window came to the front would seem to be from before that.
pub(crate) fn front_time() -> u32 {
    let mut at = 0;
    // SAFETY: the time is written into a local.
    unsafe { QueryInterruptTimePrecise(&mut at) };
    winmap::front_time_of(at)
}

/// See [`crate::let_go_of_held`]. Writes no log: what it lets go of may have been
/// typed as a password.
pub(crate) fn let_go_of_held(page: &HeldPage) {
    // Before this thread asks for anything of a desktop.
    if !crate::windesk::to_input_desktop() {
        return;
    }
    let wait = || thread::sleep(winmap::DROP_TAKES);
    let put = |held: &[(u32, bool)]| {
        let inputs = winmap::leftovers(held, &Default::default(), vk_of, vk_down);
        let records: Vec<_> = (inputs.iter())
            .map(|i| to_win(i, proto::HELPER_INPUT))
            .collect();
        records.is_empty() || send_input(&records) == records.len()
    };
    winmap::let_go_of_held(page, last_input(), tick, put, wait);
}

/// When the last input of this session came, whoever put it in.
pub(crate) fn last_input() -> Option<u32> {
    let mut last = km::LASTINPUTINFO {
        cbSize: size_of::<km::LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: a plain call.
    (unsafe { km::GetLastInputInfo(&mut last) } != 0).then_some(last.dwTime)
}

/// The virtual key of a scan code, with 0xE000 for an extended one, 0 for none.
fn vk_of(scan: u16) -> u16 {
    // SAFETY: a plain call.
    unsafe { km::MapVirtualKeyW(scan.into(), km::MAPVK_VSC_TO_VK_EX) as u16 }
}

/// Whether the system has a virtual key down.
fn vk_down(vk: u16) -> bool {
    // SAFETY: a plain call; the high bit is "down now".
    unsafe { km::GetAsyncKeyState(vk.into()) < 0 }
}

/// `SendInput`: how many of `records` the system took.
fn send_input(records: &[INPUT]) -> usize {
    let _in = crate::stray::puts_in();
    unsafe {
        SendInput(
            records.len() as u32,
            records.as_ptr(),
            size_of::<INPUT>() as i32,
        ) as usize
    }
}

impl Injector {
    /// Whether motion and buttons go in on the calling thread, the one that
    /// received them: the input helper's do only while it takes all of the
    /// client's input, and on the desktop that gets it, where the thread
    /// goes first. Neither of the two has windows or hooks, which would keep
    /// it on its desktop; one that cannot go leaves them to the injector
    /// thread.
    fn takes_direct(&mut self) -> bool {
        !self.agent || (self.whole && !self.paused && self.on_input_desktop())
    }

    /// Counts `came` motions received and `put` handed to the system on the
    /// motion thread, for the input helper's [`Tally`].
    fn tally_direct(&mut self, came: usize, put: usize) {
        if let Some(t) = &mut self.tally {
            t.moves_in += came as u64;
            t.moves_out += put as u64;
        }
    }
}

/// Whether the system has the evdev key or button `code` down.
fn code_down(code: u32) -> bool {
    winmap::is_down(code, vk_of, vk_down)
}

/// Whether the system has what `p` is of down.
fn late_down(p: &LatePress) -> bool {
    late_code(p).is_some_and(code_down)
}

/// The evdev code of `p`.
fn late_code(p: &LatePress) -> Option<u32> {
    match p.button {
        Some((button, _)) => evdev_button(button),
        None => Some(p.code),
    }
}

impl MoveNow for Injector {
    const HELPER_NOTES: bool = true;

    fn helper_settles() {
        crate::board::settle();
    }

    fn own_front() -> Option<OwnFront> {
        crate::windesk::own_front()
    }

    fn helper_put_in(word: u64, first: u64, presses: &[LatePress]) -> Option<u64> {
        // What is in front now may not be what they were made for.
        if let Some(p) = presses.first() {
            let made = Duration::from_millis(p.ago_ms.into());
            if crate::windesk::own_front().is_none_or(|own| own.one < made) {
                return None;
            }
        }
        crate::board::put_in(word, first, presses, late_down)
    }

    fn last_helper_put_in(&mut self, word: u64, first: u64, presses: &[LatePress]) -> Option<u64> {
        if !self.on_input_desktop() {
            return None;
        }
        // As that helper left it: what it had down may have been let go of
        // here since.
        let down =
            |p: &LatePress| late_down(p) || late_code(p).is_some_and(|code| self.let_go.has(code));
        self.gate.as_ref()?.last_put_in(word, first, presses, down)
    }

    fn cmds_now(&mut self, cmds: &mut Vec<Cmd>) -> bool {
        if !self.takes_direct() {
            return false;
        }
        self.apply(cmds, Instant::now());
        true
    }

    /// One `SendInput` of one absolute move, as `apply` does for a lone
    /// motion, with no allocation. A failed `SendInput` (another desktop is
    /// active) is logged and not retried, as in `apply`.
    fn move_now(&mut self, p: Pos) -> bool {
        if self.gate.as_mut().is_some_and(Gate::closed) {
            return true;
        }
        if self.state.state.held() != 0 {
            return self.path_now(&[p]);
        }
        if !self.takes_direct() {
            return false;
        }
        let place = self.state.state.motion(p);
        self.tally_direct(1, usize::from(place.is_some()));
        let Some(Pos { x, y, .. }) = place else {
            return true;
        };
        self.moves += 1;
        self.status.count_motion();
        self.last_put = Some((x, y));
        self.inputs.clear();
        let op = Op::MoveTo {
            x: x as f32,
            y: y as f32,
        };
        if winmap::inputs_of(&op, &self.layout.desk, &mut self.inputs) {
            let record = [to_win(&self.inputs[0], self.extra)];
            self.send(&record);
        }
        self.log_stats();
        true
    }

    /// One `SendInput` of an absolute move for each place of a stroke
    /// [`winmap::Turns`] chooses: the newest is at most
    /// [`crate::inject::SHAPE_BUDGET`] later than alone. Those where the
    /// stroke turns are not merged with the ones after them in the window's
    /// mouse messages ([`winmap::uncoalesced`]). The rest is, with the ones
    /// that come next: a window that is behind goes on to where the cursor
    /// is.
    fn path_now(&mut self, points: &[Pos]) -> bool {
        if self.gate.as_mut().is_some_and(Gate::closed) {
            return true;
        }
        if !self.takes_direct() {
            return false;
        }
        let mut places = std::mem::take(&mut self.places);
        let mut records = std::mem::take(&mut self.records);
        let keep = self.cost.keep_shape();
        let every = Keep {
            all: usize::MAX,
            most: usize::MAX,
        };
        let from = self.last_put;
        let held = self.state.state.path(points, every, &mut places) != Picked::Newest;
        let mut chosen = std::mem::take(&mut self.chosen);
        let picked = if held && !places.is_empty() {
            self.turns
                .choose(from, &places, keep, Instant::now(), &mut chosen)
        } else {
            chosen.clear();
            chosen.extend((0..places.len()).map(|i| (i, false)));
            Picked::Newest
        };
        self.tally_direct(points.len(), chosen.len());
        if let Some(p) = places.last() {
            self.last_put = Some(p.whole());
        }
        if points.len() > 1 {
            self.stroke_in += points.len() as u64;
            self.stroke_out += chosen.len() as u64;
        }
        if let Picked::Shape { short } = picked {
            self.stroke_shape += chosen.len() as u64;
            self.stroke_short += u64::from(short);
        }
        records.clear();
        for &(i, apart) in &chosen {
            let Pos { x, y, .. } = places[i];
            self.inputs.clear();
            let op = Op::MoveTo {
                x: x as f32,
                y: y as f32,
            };
            if winmap::inputs_of(&op, &self.layout.desk, &mut self.inputs) {
                let mut input = self.inputs[0];
                if apart {
                    input = winmap::uncoalesced(input);
                }
                records.push(to_win(&input, self.extra));
                self.moves += 1;
                self.status.count_motion();
            }
        }
        if !records.is_empty() {
            self.send(&records);
        }
        self.places = places;
        self.chosen = chosen;
        self.records = records;
        self.log_stats();
        true
    }
}

/// Hides the cursor where it was left when it went over to another screen.
///
/// The cover is a window of one pixel under the cursor, above the others,
/// almost transparent and with no cursor shape, so the cursor does not show
/// there. It is the server's veil over one pixel only: the windows around it
/// get this computer's own input as before, and the first move of its own
/// mouse takes the cursor off the cover, where it shows at once. A press on
/// the cover takes it down. While the input helper keeps a button of a drag
/// thrown over a border down here, the cover waits for it
/// ([`winmap::cover_waits`]): on top of the strip there, it would take the
/// drag. Nothing of the system's is changed, so nothing
/// stays hidden when Floe ends. The window lives on a thread of its own,
/// which ends when this is dropped.
struct Cover {
    thread: u32,
}

impl Cover {
    /// `None` (logged) when the window cannot be made.
    fn start() -> Option<Cover> {
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("cover".into())
            .spawn(move || cover_thread(&tx));
        if let Err(e) = spawned {
            log(format!("the cursor stays in sight when it leaves: {e}"));
            return None;
        }
        rx.recv().ok().flatten().map(|thread| Cover { thread })
    }

    /// Puts the cover under the cursor (`on`), and once more shortly after
    /// when `again`, or takes it down.
    fn put(&self, on: bool, again: bool) {
        let what = match (on, again) {
            (false, _) => 0,
            (true, false) => 1,
            (true, true) => 2,
        };
        unsafe { PostThreadMessageW(self.thread, WM_COVER, what, 0) };
    }
}

impl Drop for Cover {
    fn drop(&mut self) {
        unsafe { PostThreadMessageW(self.thread, WM_QUIT, 0, 0) };
    }
}

/// Makes the cover, sends this thread's id (`None` when there is no cover)
/// and serves it until `WM_QUIT`.
fn cover_thread(ready: &Sender<Option<u32>>) {
    let class: Vec<u16> = "FloeCover".encode_utf16().chain(Some(0)).collect();
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(cover_proc),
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
            null_mut(),
            null(),
        )
    };
    if hwnd.is_null() {
        log(format!(
            "the cursor stays in sight when it leaves: no window to hide it under: {}",
            std::io::Error::last_os_error()
        ));
        let _ = ready.send(None);
        return;
    }
    // Alpha 1, not 0: a fully transparent window lets the mouse through.
    unsafe { SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA) };
    // The window made this thread's message queue: what is posted from now
    // on waits there.
    let _ = ready.send(Some(unsafe { GetCurrentThreadId() }));
    // Since when it waits for a button.
    let mut asked = None;
    let mut msg: MSG = unsafe { zeroed() };
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        let told = msg.hwnd.is_null() && msg.message == WM_COVER;
        let looks = msg.hwnd == hwnd && msg.message == WM_TIMER && msg.wParam == WAIT;
        if told {
            unsafe {
                KillTimer(hwnd, FOLLOW);
                KillTimer(hwnd, WAIT);
            }
            asked = (msg.wParam == 2).then(Instant::now);
        }
        if (told || looks)
            && let Some(since) = asked
        {
            if winmap::cover_waits(crate::windesk::button_held(), since.elapsed()) {
                unsafe { SetTimer(hwnd, WAIT, COVER_WAITS, None) };
                continue;
            }
            asked = None;
            unsafe { KillTimer(hwnd, WAIT) };
            cover_cursor(hwnd);
            unsafe { SetTimer(hwnd, FOLLOW, COVER_AGAIN, None) };
            continue;
        }
        if told {
            match msg.wParam {
                0 => unsafe {
                    ShowWindow(hwnd, SW_HIDE);
                },
                _ => cover_cursor(hwnd),
            }
            continue;
        }
        unsafe { DispatchMessageW(&msg) };
    }
    unsafe { DestroyWindow(hwnd) };
}

/// Puts the cover on the pixel under the cursor and blanks the cursor. It
/// stays blank once the system asks the cover for its shape
/// (`WM_SETCURSOR`), which it does for the window now under the cursor.
fn cover_cursor(hwnd: HWND) {
    let mut p = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut p) } == 0 {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            p.x,
            p.y,
            1,
            1,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        SetCursor(null_mut());
    }
}

unsafe extern "system" fn cover_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            unsafe { SetCursor(null_mut()) };
            1
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_TIMER => {
            unsafe { KillTimer(hwnd, wparam) };
            if unsafe { IsWindowVisible(hwnd) } != 0 {
                cover_cursor(hwnd);
            }
            0
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
            unsafe { ShowWindow(hwnd, SW_HIDE) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
