//! Windows injector: `SendInput` on a thread of its own, and for motion on
//! the motion thread (see `DirectMotion`).
//!
//! The process is made Per-Monitor-V2 DPI aware so monitor rectangles and
//! the virtual desktop are physical pixels. The monitors are the screen
//! regions; their bounding box, the virtual desktop, is the size `Hello`
//! reports. Absolute moves are normalized against the virtual desktop
//! (`MOUSEEVENTF_VIRTUALDESK`), keys go as scan codes. The layout is read
//! again every `SCREEN_POLL`, so a monitor change reaches the server.

use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::Foundation::{LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    self as km, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, MOUSEINPUT, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    XBUTTON1, XBUTTON2,
};
use windows_sys::core::BOOL;

use proto::status::Status;

use crate::ClientError;
use crate::cliplink::ClipLink;
use crate::inject::{
    Cmd, CmdReceiver, Ignored, MoveNow, Op, Rect, Screen, Shared, State, cmd_channel, coalesce,
};
use crate::session::{Event, InjectorHandle};
use crate::winmap::{self, Input, Repeating};

const SCREEN_POLL: Duration = Duration::from_secs(1);
const STATS_EVERY: Duration = Duration::from_secs(1);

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
    eprintln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Makes the process DPI aware, opens the clipboard and starts the injector
/// thread. The first screen layout is sent as [`Event::Screen`] before this
/// returns.
pub(crate) fn start(
    events: Sender<Event>,
    status: Arc<Status>,
) -> Result<(InjectorHandle, JoinHandle<()>), ClientError> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let layout = Layout::read().ok_or_else(|| ClientError::Injector("no monitor found".into()))?;
    log(format!("virtual desktop {}", layout.desk));
    let clip = join_clipboard();
    let _ = events.send(Event::Screen(layout.screen.clone()));
    let (tx, rx) = cmd_channel();
    let shared = Arc::new(Shared::new(
        Injector {
            state: Repeating::new(State::new(layout.screen.clone())),
            layout,
            events,
            status,
            moves: 0,
            coalesced: 0,
            stats_at: Instant::now(),
            ignored_logged: Ignored::default(),
            unmapped: Vec::new(),
            inputs: Vec::new(),
            failing: false,
            failures: 0,
            input_us: PATH_INPUT_US_START,
        },
        &rx,
    ));
    let direct = shared.clone();
    let thread = thread::Builder::new()
        .name("inject".into())
        .spawn(move || {
            proto::prio::raise_current_thread("inject");
            let why = run(&shared, &rx);
            let _ = shared.lock().events.send(Event::InjectorFailed(why));
        })?;
    Ok((
        InjectorHandle {
            cmds: tx,
            clip,
            direct: Some(direct),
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
    stats_at: Instant,
    ignored_logged: Ignored,
    /// Key codes and buttons already logged as having no Windows mapping.
    unmapped: Vec<String>,
    /// Kept from motion to motion, so a motion allocates nothing.
    inputs: Vec<Input>,
    /// The last `SendInput` failed; the next success is logged.
    failing: bool,
    failures: u64,
    /// What one input costs `SendInput` here, in microseconds, averaged.
    input_us: f64,
}

/// The `inject` thread: runs until the connection side goes away; returns why.
fn run(shared: &Shared<Injector>, rx: &CmdReceiver) -> String {
    let mut batch = Vec::new();
    let mut screen_at = Instant::now();
    loop {
        match rx.recv_timeout(SCREEN_POLL) {
            Ok(c) => {
                batch.push(c);
                batch.extend(rx.try_iter());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return "stopped".into(),
        }
        if screen_at.elapsed() >= SCREEN_POLL {
            // Read without the lock, so the motion thread does not wait.
            if let Some(layout) = Layout::read() {
                shared.lock().check_layout(layout);
            }
            screen_at = Instant::now();
        }
        let mut inj = shared.lock();
        if !batch.is_empty() {
            let received = batch.len();
            inj.apply(&mut batch);
            rx.applied(received);
            batch.clear();
        }
        inj.log_stats();
    }
}

impl Injector {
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

    fn apply(&mut self, batch: &mut Vec<Cmd>) {
        self.coalesced += coalesce(batch) as u64;
        let mut ops = Vec::new();
        let was = self.state.state.entered();
        for c in batch.iter() {
            self.state.handle(*c, &mut ops);
        }
        let st = &self.state.state;
        if was && !st.entered() && st.ignored != self.ignored_logged {
            log(format!(
                "ignored so far: {:?}, repeats passed on {}",
                st.ignored, self.state.repeats
            ));
            self.ignored_logged = st.ignored;
        }
        let mut inputs = Vec::with_capacity(ops.len());
        for op in &ops {
            if matches!(op, Op::MoveTo { .. }) {
                self.moves += 1;
                self.status.count_motion();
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
        }
        if inputs.is_empty() {
            return;
        }
        let records: Vec<INPUT> = inputs.iter().map(to_win).collect();
        self.send(&records);
    }

    /// `SendInput`, logging when it starts and stops failing.
    fn send(&mut self, records: &[INPUT]) {
        let started = Instant::now();
        let sent = unsafe {
            SendInput(
                records.len() as u32,
                records.as_ptr(),
                size_of::<INPUT>() as i32,
            )
        };
        if !records.is_empty() {
            let each = started.elapsed().as_secs_f64() * 1e6 / records.len() as f64;
            self.input_us += (each - self.input_us) / 32.0;
        }
        if sent as usize == records.len() {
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
            log(format!(
                "injected {}/s absolute moves (coalesced {}, failed batches {})",
                (self.moves as f64 / elapsed.as_secs_f64()).round(),
                self.coalesced,
                self.failures
            ));
        }
        self.moves = 0;
        self.coalesced = 0;
        self.failures = 0;
        self.stats_at = Instant::now();
    }
}

/// How much later the newest position of a burst may go in than alone, so
/// that some of the positions before it go in with it.
const PATH_BUDGET_US: f64 = 1000.0;
/// What one input is taken to cost before it was measured.
const PATH_INPUT_US_START: f64 = 350.0;

impl MoveNow for Injector {
    /// One `SendInput` of one absolute move, as `apply` does for a lone
    /// motion, with no allocation. A failed `SendInput` (another desktop is
    /// active) is logged and not retried, as in `apply`.
    fn move_now(&mut self, x: i32, y: i32) -> bool {
        let Some((x, y)) = self.state.state.motion(x, y) else {
            return true;
        };
        self.moves += 1;
        self.status.count_motion();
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

    /// The newest position and as many before it, evenly spread, as
    /// `SendInput` takes in [`PATH_BUDGET_US`] beyond the newest alone, in
    /// one call: a stroke keeps more of its shape, and the newest is at most
    /// that much later than alone.
    fn path_now(&mut self, points: &[(i32, i32)]) -> bool {
        let extra = (PATH_BUDGET_US / self.input_us.max(1.0)) as usize;
        let n = points.len();
        let keep = (extra + 1).clamp(1, n);
        let mut records = Vec::with_capacity(keep);
        for &(x, y) in (1..=keep).map(|k| &points[k * n / keep - 1]) {
            let Some((x, y)) = self.state.state.motion(x, y) else {
                continue;
            };
            self.inputs.clear();
            let op = Op::MoveTo {
                x: x as f32,
                y: y as f32,
            };
            if winmap::inputs_of(&op, &self.layout.desk, &mut self.inputs) {
                records.push(to_win(&self.inputs[0]));
                self.moves += 1;
                self.status.count_motion();
            }
        }
        if !records.is_empty() {
            self.send(&records);
        }
        self.log_stats();
        true
    }
}
