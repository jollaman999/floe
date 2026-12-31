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
use std::ops::Range;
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
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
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

use proto::status::Status;

use crate::ClientError;
use crate::cliplink::ClipLink;
use crate::inject::{
    Cmd, CmdReceiver, Ignored, InputCost, Keep, MoveNow, Op, Picked, Pos, Rect, Screen, Shared,
    State, Steps, Tally, apply_turns, cmd_channel, coalesce, evdev_button,
};
use crate::pass::pass;
use crate::press::{Kind, Presses, Ways, Went};
use crate::press_win::{self, InputInjector};
use crate::session::{Event, InjectorHandle};
use crate::turn::{self, Sent};
use crate::winmap::{self, Input, Repeating, Taken};

const SCREEN_POLL: Duration = Duration::from_secs(1);
const STATS_EVERY: Duration = Duration::from_secs(1);
/// How often the input helper looks for another input desktop.
const DESKTOP_POLL: Duration = Duration::from_millis(200);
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

pub(crate) fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Makes the process DPI aware, opens the clipboard and starts the injector
/// thread. The first screen layout is sent as [`Event::Screen`] before this
/// returns. The input helper (`agent`) opens no clipboard, and moves its
/// injecting threads to the input desktop. While the two sides take turns it
/// injects only on its own thread, and where the user's client cannot.
pub(crate) fn start(
    events: Sender<Event>,
    status: Arc<Status>,
    agent: bool,
) -> Result<(InjectorHandle, JoinHandle<()>), ClientError> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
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
            whole: false,
            whole_until_left: false,
            taking: false,
            taken: Taken::default(),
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
            quick: Quick::new(agent),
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

fn to_win(i: &Input) -> INPUT {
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
                    dwExtraInfo: 0,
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
    /// Puts the presses in that take `SendInput` long.
    quick: Option<Quick>,
}

/// See [`crate::press`].
struct Quick {
    presses: Presses,
    injector: InputInjector,
    /// The input helper leaves it be where a window is raised (for tests).
    unraised_only: bool,
}

impl Quick {
    fn new(agent: bool) -> Option<Quick> {
        Some(Quick {
            injector: InputInjector::new(agent)?,
            presses: press_win::presses(),
            unraised_only: press_win::unraised_only(),
        })
    }

    /// See [`Presses::handed_over`].
    fn handed_over(&mut self) {
        self.presses.handed_over();
        press_win::keep(self.presses);
    }
}

/// The records of one [`Injector::send`] on their way in.
struct OnTheWay<'a> {
    inj: &'a mut Injector,
    quick: &'a mut InputInjector,
    unraised_only: bool,
    records: &'a [INPUT],
}

impl Ways for OnTheWay<'_> {
    fn send(&mut self, range: Range<usize>) -> usize {
        self.inj.put_in(&self.records[range])
    }

    /// Not on another desktop than the user's, nor for the user's client in
    /// the way of a window that drops its input.
    fn reaches(&mut self) -> bool {
        use crate::windesk::{follow_at_user, input_desktop, input_raised, thread_desktop};
        if self.inj.agent {
            return follow_at_user() && !(self.unraised_only && input_raised());
        }
        !input_raised() && input_desktop().is_some_and(|d| thread_desktop() == Some(d))
    }

    fn tells(&mut self, button: u8) -> bool {
        press_win::tells(button)
    }

    fn came(&mut self, button: u8) -> bool {
        press_win::came(button)
    }

    fn inject(&mut self, button: u8, down: bool, blind: bool) -> Went {
        let went = self.quick.put(button, down, blind);
        // One more step, for whoever looks whether the injector gets on.
        self.inj.steps.put(1, self.inj.cost, |_| 1);
        went
    }
}

fn kind_of(record: &INPUT) -> Kind {
    if record.r#type != INPUT_MOUSE {
        return Kind::Other;
    }
    // SAFETY: a mouse record, as its type says.
    let m = unsafe { record.Anonymous.mi };
    let (button, down) = match m.dwFlags {
        km::MOUSEEVENTF_LEFTDOWN => (0, true),
        km::MOUSEEVENTF_LEFTUP => (0, false),
        km::MOUSEEVENTF_RIGHTDOWN => (1, true),
        km::MOUSEEVENTF_RIGHTUP => (1, false),
        km::MOUSEEVENTF_MIDDLEDOWN => (2, true),
        km::MOUSEEVENTF_MIDDLEUP => (2, false),
        f @ (km::MOUSEEVENTF_XDOWN | km::MOUSEEVENTF_XUP) => {
            let button = if m.mouseData == u32::from(XBUTTON1) {
                3
            } else {
                4
            };
            (button, f == km::MOUSEEVENTF_XDOWN)
        }
        f if f & km::MOUSEEVENTF_MOVE != 0 => return Kind::Move(m.dx, m.dy),
        _ => return Kind::Other,
    };
    Kind::Button { button, down }
}

/// Whether the input goes to another side with `c`, comes from it, or ends
/// (see [`Presses::handed_over`]).
fn hands_over(c: &Cmd) -> bool {
    matches!(
        c,
        Cmd::Disconnected | Cmd::Helped(_) | Cmd::Beside { .. } | Cmd::Kept
    )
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
        if let Some(at) = shared.lock().taken.look_at() {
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
        if !pass(rx, &mut batch, wait, apply, look) {
            return "stopped".into();
        }
        let mut inj = shared.lock();
        inj.let_go_of_leftovers();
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
        if let Some(q) = &mut self.quick {
            q.handed_over();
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
    /// where it was put, and what is held is let go of there.
    fn on_another_desktop(&mut self) {
        if let Some(q) = &mut self.quick {
            q.handed_over();
        }
        self.state.state.forget_position();
        self.first_in = Some((
            crate::windesk::switched_at().unwrap_or_else(Instant::now),
            "the input desktop switched",
        ));
    }

    /// What `c` changes of who has the input, before it is applied.
    fn note(&mut self, c: Cmd) {
        match c {
            Cmd::Helped(true) => {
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
            Cmd::HoldsKey { code, down } => self.taken.take(code, down, Instant::now()),
            Cmd::HoldsButton { button, down } => {
                if let Some(code) = evdev_button(button) {
                    self.taken.take(code, down, Instant::now());
                }
            }
            _ => {}
        }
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
        let held = self.state.state.pressed().collect();
        // SAFETY: plain calls; the high bit is "down now".
        let inputs = winmap::leftovers(
            &taken,
            &held,
            |scan| unsafe { km::MapVirtualKeyW(scan.into(), km::MAPVK_VSC_TO_VK_EX) as u16 },
            |vk| unsafe { km::GetAsyncKeyState(vk.into()) < 0 },
        );
        if inputs.is_empty() {
            return;
        }
        log(format!(
            "putting right {} key(s) and button(s) the other side left up or down",
            inputs.len()
        ));
        let records: Vec<INPUT> = inputs.iter().map(to_win).collect();
        self.send(&records);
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

    /// Puts `batch` in, taken off the queue at `since`.
    fn apply(&mut self, batch: &mut Vec<Cmd>, since: Instant) {
        if self.agent && self.whole {
            let on = self.on_input_desktop();
            self.pause(!on);
        }
        if batch.contains(&Cmd::Kept) {
            // Looked at now: once the input left, what this side holds does
            // not tell any more what is to stay down.
            self.taken.leaves(Instant::now());
            self.let_go_of_leftovers();
            self.taken.all();
        }
        if let Some(t) = &mut self.tally {
            for c in batch.iter() {
                t.received(c, self.paused);
            }
        }
        self.coalesced += coalesce(batch, &self.state.state, self.cost.keep_shape()) as u64;
        let mut ops = Vec::new();
        let held = self.state.state.held().count_ones();
        let was = self.state.state.entered();
        let was_away = self.state.state.away();
        // How many of the ops come before the input was handed over.
        let mut handed = None;
        for c in batch.iter() {
            self.note(*c);
            if self.quick.is_some() && handed.is_none() && hands_over(c) {
                handed = Some(ops.len());
            }
            if self.paused {
                self.state.handle_paused(*c, &mut ops);
            } else {
                self.state.handle(*c, &mut ops);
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
        let mut before = None;
        for (i, op) in ops.iter().enumerate() {
            let first = inputs.len();
            if handed == Some(i) {
                before = Some(first);
            }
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
        }
        let records: Vec<INPUT> = inputs.iter().map(to_win).collect();
        let mut rest = &records[..];
        if handed.is_some() {
            let (first, then) = records.split_at(before.unwrap_or(records.len()));
            if !first.is_empty() {
                self.send(first);
            }
            if let Some(q) = &mut self.quick {
                q.handed_over();
            }
            rest = then;
        }
        if !rest.is_empty() {
            self.send(rest);
        }
        if records.is_empty() {
            return;
        }
        self.state.state.went_in(batch, since);
    }

    /// [`Steps::put`] with `SendInput`: how many went in.
    fn put_in(&mut self, records: &[INPUT]) -> usize {
        let cost = &mut self.cost;
        self.steps.put(records.len(), *cost, |piece| {
            let started = Instant::now();
            let sent = send_input(&records[piece.clone()]);
            cost.measured_call(started.elapsed(), piece.len());
            sent
        })
    }

    /// `SendInput`, or for the presses it takes long over the
    /// `InputInjector`, logging when it starts and stops failing. For the input
    /// helper that takes all of the client's input, what the system did not
    /// take as the input desktop switched goes in on the one it switched to.
    fn send(&mut self, records: &[INPUT]) {
        let switches = crate::windesk::switches();
        let mut sent = if let Some(mut quick) = self.quick.take() {
            let was = quick.presses;
            let mut ways = OnTheWay {
                inj: self,
                quick: &mut quick.injector,
                unraised_only: quick.unraised_only,
                records,
            };
            let kind = |i: usize| kind_of(&records[i]);
            let sent = quick.presses.put(records.len(), kind, &mut ways);
            if quick.presses.again() != was.again() {
                press_win::keep(quick.presses);
            }
            self.quick = Some(quick);
            sent
        } else {
            self.put_in(records)
        };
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

/// `SendInput`: how many of `records` the system took.
fn send_input(records: &[INPUT]) -> usize {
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

impl MoveNow for Injector {
    const HELPER_NOTES: bool = true;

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
            let record = [to_win(&self.inputs[0])];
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
                records.push(to_win(&input));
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
/// the cover takes it down. Nothing of the system's is changed, so nothing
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
    let mut msg: MSG = unsafe { zeroed() };
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        if msg.hwnd.is_null() && msg.message == WM_COVER {
            unsafe { KillTimer(hwnd, 1) };
            if msg.wParam != 0 {
                cover_cursor(hwnd);
                if msg.wParam == 2 {
                    unsafe { SetTimer(hwnd, 1, COVER_AGAIN, None) };
                }
            } else {
                unsafe { ShowWindow(hwnd, SW_HIDE) };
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

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT};

    #[test]
    fn a_record_is_told_as_the_button_it_is_of() {
        let desk = Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        };
        let kinds = |op| {
            let mut out = Vec::new();
            assert!(winmap::inputs_of(&op, &desk, &mut out));
            out.iter().map(|i| kind_of(&to_win(i))).collect::<Vec<_>>()
        };
        let buttons = [
            BUTTON_LEFT,
            BUTTON_RIGHT,
            BUTTON_MIDDLE,
            BUTTON_BACK,
            BUTTON_FORWARD,
        ];
        for (b, button) in (0..).zip(buttons) {
            let code = evdev_button(button).unwrap();
            for down in [true, false] {
                let want = [Kind::Button { button: b, down }];
                assert_eq!(kinds(Op::Button { code, down }), want);
            }
        }
        let moves = kinds(Op::MoveTo { x: 0.0, y: 50.0 });
        assert!(
            matches!(moves[..], [Kind::Move(x, y)] if x < y),
            "{moves:?}"
        );
        assert_eq!(kinds(Op::Scroll { dx: 1, dy: 1 }), [Kind::Other; 2]);
        assert_eq!(
            kinds(Op::Key {
                code: 30,
                down: true
            }),
            [Kind::Other]
        );
    }
}
