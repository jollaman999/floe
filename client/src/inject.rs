//! What to inject, independent of how: turns control and motion messages into
//! evdev-level operations, tracks held keys and buttons, and maps server
//! coordinates onto the screen regions.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvError, RecvTimeoutError, SendError, Sender, TryIter};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use proto::{BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT};

/// evdev button codes (linux/input-event-codes.h).
pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;
pub const BTN_SIDE: u32 = 0x113;
pub const BTN_EXTRA: u32 = 0x114;

/// Maps a `proto::BUTTON_*` value to its evdev code.
pub fn evdev_button(button: u8) -> Option<u32> {
    match button {
        BUTTON_LEFT => Some(BTN_LEFT),
        BUTTON_MIDDLE => Some(BTN_MIDDLE),
        BUTTON_RIGHT => Some(BTN_RIGHT),
        BUTTON_BACK => Some(BTN_SIDE),
        BUTTON_FORWARD => Some(BTN_EXTRA),
        _ => None,
    }
}

/// A rectangle in compositor logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.w)
    }

    fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.h)
    }

    fn contains(&self, x: i64, y: i64) -> bool {
        x >= i64::from(self.x) && x < self.right() && y >= i64::from(self.y) && y < self.bottom()
    }

    /// The point of this rectangle closest to (x, y).
    fn clamp(&self, x: i64, y: i64) -> (i64, i64) {
        let cx = x.clamp(i64::from(self.x), self.right() - 1);
        let cy = y.clamp(i64::from(self.y), self.bottom() - 1);
        (cx, cy)
    }
}

impl fmt::Display for Rect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}+{}+{}", self.w, self.h, self.x, self.y)
    }
}

/// The area the absolute pointer can reach: one or more regions (monitors).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    regions: Vec<Rect>,
    bounds: Rect,
    /// Display scale in percent, sent to the server.
    scale_pct: u16,
}

impl Screen {
    /// `None` when no region has an area.
    pub fn new(regions: Vec<Rect>) -> Option<Screen> {
        let mut regions: Vec<Rect> = regions.into_iter().filter(|r| r.w > 0 && r.h > 0).collect();
        regions.sort_by_key(|r| (r.y, r.x, r.w, r.h));
        regions.dedup();
        let first = regions.first()?;
        let (mut x0, mut y0) = (i64::from(first.x), i64::from(first.y));
        let (mut x1, mut y1) = (first.right(), first.bottom());
        for r in &regions[1..] {
            x0 = x0.min(i64::from(r.x));
            y0 = y0.min(i64::from(r.y));
            x1 = x1.max(r.right());
            y1 = y1.max(r.bottom());
        }
        let bounds = Rect {
            x: i32::try_from(x0).ok()?,
            y: i32::try_from(y0).ok()?,
            w: u32::try_from(x1 - x0).ok()?,
            h: u32::try_from(y1 - y0).ok()?,
        };
        Some(Screen {
            regions,
            bounds,
            scale_pct: 100,
        })
    }

    /// Bounding box of all regions; its size is what `Hello` reports.
    pub fn bounds(&self) -> Rect {
        self.bounds
    }

    /// The regions from the top left of [`Screen::bounds`], as `Hello` lists
    /// them (the first [`proto::MAX_MONITORS`]).
    pub fn monitors(&self) -> Vec<proto::Monitor> {
        self.regions
            .iter()
            .take(proto::MAX_MONITORS)
            .map(|r| proto::Monitor {
                x: r.x - self.bounds.x,
                y: r.y - self.bounds.y,
                w: r.w,
                h: r.h,
            })
            .collect()
    }

    /// The same screen with display scale `pct` percent.
    pub fn with_scale_pct(mut self, pct: u16) -> Screen {
        self.scale_pct = pct;
        self
    }

    /// Display scale in percent (100 = no scaling).
    pub fn scale_pct(&self) -> u16 {
        self.scale_pct
    }

    /// Maps server coordinates (origin at the top left of the bounding box)
    /// to compositor coordinates, moved onto the nearest region when the point
    /// falls outside every region.
    pub fn map(&self, x: i32, y: i32) -> (i32, i32) {
        let px = i64::from(self.bounds.x) + i64::from(x);
        let py = i64::from(self.bounds.y) + i64::from(y);
        if self.regions.iter().any(|r| r.contains(px, py)) {
            return (px as i32, py as i32);
        }
        let (cx, cy) = self
            .regions
            .iter()
            .map(|r| r.clamp(px, py))
            .min_by_key(|&(cx, cy)| i128::from(cx - px).pow(2) + i128::from(cy - py).pow(2))
            .expect("a screen has at least one region");
        (cx as i32, cy as i32)
    }
}

impl fmt::Display for Screen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.bounds.w, self.bounds.h)?;
        if self.regions.len() > 1 || self.regions[0] != self.bounds {
            f.write_str(" (regions")?;
            for r in &self.regions {
                write!(f, " {r}")?;
            }
            f.write_str(")")?;
        }
        if self.scale_pct != 100 {
            write!(f, " scale {}%", self.scale_pct)?;
        }
        Ok(())
    }
}

/// Input from the server, as the injector receives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Enter {
        x: i32,
        y: i32,
    },
    Motion {
        x: i32,
        y: i32,
    },
    Leave,
    Key {
        code: u32,
        down: bool,
    },
    Button {
        button: u8,
        down: bool,
    },
    Wheel {
        dx: i32,
        dy: i32,
    },
    /// The connection to the server ended.
    Disconnected,
}

/// One evdev-level operation for the injector backend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Op {
    /// Absolute position in compositor logical pixels.
    MoveTo {
        x: f32,
        y: f32,
    },
    Key {
        code: u32,
        down: bool,
    },
    Button {
        code: u32,
        down: bool,
    },
    /// Discrete scroll, 120 per notch, positive = down / right (libei).
    Scroll {
        dx: i32,
        dy: i32,
    },
}

/// The sending side of the injector's command queue.
///
/// A sender made by [`cmd_channel`] counts the commands sent and not yet
/// applied, so the motion thread can tell whether a motion may skip the queue
/// (see [`DirectMotion`]). One made from a plain `Sender` counts nothing.
/// Every sender also follows the buttons it has pressed and not let go (see
/// [`CmdSender::button_held`]); its clones share them.
#[derive(Debug, Clone)]
pub struct CmdSender {
    tx: Sender<Cmd>,
    backlog: Option<Arc<AtomicUsize>>,
    held: Arc<AtomicU32>,
}

impl CmdSender {
    pub fn send(&self, cmd: Cmd) -> Result<(), SendError<Cmd>> {
        // Counted before it can be applied, so the count never goes below zero.
        if let Some(b) = &self.backlog {
            b.fetch_add(1, Ordering::AcqRel);
        }
        self.tx
            .send(cmd)
            .inspect(|_| self.follow(cmd))
            .inspect_err(|_| {
                if let Some(b) = &self.backlog {
                    b.fetch_sub(1, Ordering::AcqRel);
                }
            })
    }

    /// Whether a button sent down is not sent up yet, as [`State`] will
    /// have it once the commands sent are applied.
    pub fn button_held(&self) -> bool {
        self.held.load(Ordering::Acquire) != 0
    }

    fn follow(&self, cmd: Cmd) {
        match cmd {
            Cmd::Button { button, down } => {
                let Some(bit) = button_bit(button) else {
                    return;
                };
                if down {
                    self.held.fetch_or(bit, Ordering::AcqRel);
                } else {
                    self.held.fetch_and(!bit, Ordering::AcqRel);
                }
            }
            Cmd::Leave | Cmd::Disconnected => self.held.store(0, Ordering::Release),
            _ => {}
        }
    }
}

impl From<Sender<Cmd>> for CmdSender {
    fn from(tx: Sender<Cmd>) -> CmdSender {
        CmdSender {
            tx,
            backlog: None,
            held: Arc::default(),
        }
    }
}

/// The bit of a `proto::BUTTON_*` value among the buttons held, for those
/// [`State`] injects.
fn button_bit(button: u8) -> Option<u32> {
    evdev_button(button).map(|code| 1 << (code - BTN_LEFT))
}

/// The injector thread's side of the command queue.
#[derive(Debug)]
pub struct CmdReceiver {
    rx: Receiver<Cmd>,
    backlog: Arc<AtomicUsize>,
}

impl CmdReceiver {
    /// Only the libei injector waits without a timeout.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn recv(&self) -> Result<Cmd, RecvError> {
        self.rx.recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Cmd, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    pub fn try_iter(&self) -> TryIter<'_, Cmd> {
        self.rx.try_iter()
    }

    /// Marks `n` received commands as applied. Call it while holding the
    /// lock [`DirectMotion::motion`] takes, after applying them, so a motion
    /// never goes in ahead of a command sent before it.
    pub fn applied(&self, n: usize) {
        self.backlog.fetch_sub(n, Ordering::AcqRel);
    }

    /// The count a [`Shared`] checks before injecting a motion itself.
    pub fn backlog(&self) -> Arc<AtomicUsize> {
        self.backlog.clone()
    }
}

/// A command queue whose sender counts what waits in it.
pub fn cmd_channel() -> (CmdSender, CmdReceiver) {
    let (tx, rx) = mpsc::channel();
    let backlog = Arc::new(AtomicUsize::new(0));
    (
        CmdSender {
            tx,
            backlog: Some(backlog.clone()),
            held: Arc::default(),
        },
        CmdReceiver { rx, backlog },
    )
}

/// Injects a motion on the thread that received it.
///
/// Handing each motion to the injector thread costs a wakeup of that thread
/// (and a context switch) per motion, which shows in the latency tail. The
/// motion thread injects through this instead, unless commands sent before
/// the motion still wait in the queue.
pub trait DirectMotion: Send + Sync {
    /// Moves the cursor to the server position (x, y) now. False when it
    /// did not: commands sent earlier are not applied yet, or the injector
    /// failed. The caller then sends it as [`Cmd::Motion`], behind them.
    fn motion(&self, x: i32, y: i32) -> bool;

    /// Like [`DirectMotion::motion`] for server positions that came at once,
    /// oldest first, while a button is held: by default the newest alone,
    /// where the injector moves through them (see [`MoveNow::path_now`]).
    fn path(&self, points: &[(i32, i32)]) -> bool {
        points.last().is_none_or(|&(x, y)| self.motion(x, y))
    }
}

/// What an injector does with a motion injected on the motion thread.
pub trait MoveNow: Send {
    /// Like applying `Cmd::Motion { x, y }` alone, without allocating;
    /// false when the injector cannot inject any more.
    fn move_now(&mut self, x: i32, y: i32) -> bool;

    /// Server positions that came at once, oldest first, moved through now
    /// in one go, as many as [`State::path`] keeps; by default the newest
    /// alone.
    fn path_now(&mut self, points: &[(i32, i32)]) -> bool {
        points.last().is_none_or(|&(x, y)| self.move_now(x, y))
    }
}

/// An injector that is not there yet queues every motion.
impl<T: MoveNow> MoveNow for Option<T> {
    fn move_now(&mut self, x: i32, y: i32) -> bool {
        self.as_mut().is_some_and(|t| t.move_now(x, y))
    }

    fn path_now(&mut self, points: &[(i32, i32)]) -> bool {
        self.as_mut().is_some_and(|t| t.path_now(points))
    }
}

/// An injector shared by its own thread and the motion thread.
pub struct Shared<T> {
    inner: Mutex<T>,
    backlog: Arc<AtomicUsize>,
}

impl<T> Shared<T> {
    pub fn new(inner: T, rx: &CmdReceiver) -> Shared<T> {
        Shared {
            inner: Mutex::new(inner),
            backlog: rx.backlog(),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl<T: MoveNow> DirectMotion for Shared<T> {
    fn motion(&self, x: i32, y: i32) -> bool {
        let mut inner = self.lock();
        // Checked under the lock the injector thread applies commands and
        // marks them applied under: a command sent before this motion is
        // either applied already or still counted.
        self.backlog.load(Ordering::Acquire) == 0 && inner.move_now(x, y)
    }

    fn path(&self, points: &[(i32, i32)]) -> bool {
        let mut inner = self.lock();
        self.backlog.load(Ordering::Acquire) == 0 && inner.path_now(points)
    }
}

/// How much later the newest of the positions that came at once may go in,
/// while a button is held, than it would alone, so that positions before it
/// go in with it and a stroke in a paint program keeps its shape. Half the
/// usual gap between the moves a server sends (0.9 ms at the median, measured
/// on a wireless network): the newest is in before the next one would come.
pub const STROKE_BUDGET: Duration = Duration::from_micros(500);

/// What one more position in an injection costs, measured as it goes where
/// the injection returns once done (`SendInput`, `CGEventPost`), or a figure
/// measured once where it only writes to a socket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InputCost {
    /// One more position, in µs.
    us: f64,
    /// One injection of a lone input, in µs (see [`InputCost::measured_call`]).
    alone: f64,
}

impl InputCost {
    pub const fn new(each: Duration) -> InputCost {
        let us = each.as_nanos() as f64 / 1000.0;
        InputCost { us, alone: us }
    }

    /// `inputs` positions (and other input) took `took`, each posted on its
    /// own: averaged in.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn measured(&mut self, took: Duration, inputs: usize) {
        if inputs == 0 {
            return;
        }
        let each = took.as_nanos() as f64 / 1000.0 / inputs as f64;
        self.us += (each - self.us) / 32.0;
    }

    /// One injection of `inputs` inputs together (`SendInput`) took `took`:
    /// a lone input is what one injection costs, and the inputs past the
    /// first of a larger one are what one more costs, each averaged in. One
    /// injection can cost far more than one more input in it, so what a
    /// lone input costs is not taken for what one more costs: with moves
    /// injected one at a time nearly always, that would keep the positions
    /// of a stroke to the newest alone once a lone `SendInput` passed
    /// [`STROKE_BUDGET`].
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn measured_call(&mut self, took: Duration, inputs: usize) {
        let took = took.as_nanos() as f64 / 1000.0;
        match inputs {
            0 => {}
            1 => self.alone += (took - self.alone) / 32.0,
            n => {
                let each = ((took - self.alone) / (n - 1) as f64).max(0.0);
                self.us += (each - self.us) / 32.0;
            }
        }
    }

    /// What one injection of a lone input and one more input cost, in µs,
    /// for the log.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn micros(&self) -> (f64, f64) {
        (self.alone, self.us)
    }

    /// How many positions go in together: the newest and as many before it
    /// as fit in [`STROKE_BUDGET`].
    pub fn most(&self) -> usize {
        let budget = STROKE_BUDGET.as_nanos() as f64 / 1000.0;
        1 + (budget / self.us.max(1.0)) as usize
    }
}

/// `most` of `n` positions (indices, oldest first), evenly spread and the
/// newest last; all of them when there are no more than `most`.
pub fn spread(n: usize, most: usize) -> impl Iterator<Item = usize> {
    let keep = most.clamp(1, n.max(1));
    (1..=keep)
        .map(move |k| k * n / keep)
        .filter(|&i| i > 0)
        .map(|i| i - 1)
}

/// Thins every run of `Motion`s: only the newest absolute position matters,
/// unless a button is held (in `state`, then as the commands before the run
/// press and let go): then `most` of the run, evenly spread and the newest
/// last, so a stroke keeps its shape. Returns how many were dropped.
pub fn coalesce(cmds: &mut Vec<Cmd>, state: &State, most: usize) -> usize {
    let before = cmds.len();
    let mut held = state.held();
    let mut kept = 0;
    let mut i = 0;
    while i < before {
        let run = cmds[i..]
            .iter()
            .take_while(|c| matches!(c, Cmd::Motion { .. }))
            .count();
        if run > 0 {
            let keep = if held == 0 { 1 } else { most };
            for k in spread(run, keep) {
                cmds[kept] = cmds[i + k];
                kept += 1;
            }
            i += run;
            continue;
        }
        match cmds[i] {
            Cmd::Button { button, down } => {
                if let Some(bit) = button_bit(button) {
                    held = if down { held | bit } else { held & !bit };
                }
            }
            Cmd::Leave | Cmd::Disconnected => held = 0,
            _ => {}
        }
        cmds[kept] = cmds[i];
        kept += 1;
        i += 1;
    }
    cmds.truncate(kept);
    before - kept
}

/// What the input helper of a Windows client did with the input over a
/// while, for its log: what came from the server, what of it came off its
/// turn (and so was not put in), and what `SendInput` took. Motion comes
/// over UDP and the rest over TCP, so moves in at 0 with presses in above it
/// say the motion datagrams do not reach it.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    /// Motions received.
    pub moves_in: u64,
    /// Keys, buttons and wheel received.
    pub presses_in: u64,
    /// Of those received, the ones that came off this side's turn.
    pub off_turn: u64,
    /// Absolute moves handed to the system.
    pub moves_out: u64,
    /// Inputs the system took.
    pub taken: u64,
    /// Inputs the system did not take.
    pub refused: u64,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Tally {
    /// Counts `cmd` as received, off this side's turn when `paused`.
    pub fn received(&mut self, cmd: &Cmd, paused: bool) {
        match cmd {
            Cmd::Motion { .. } => self.moves_in += 1,
            Cmd::Key { .. } | Cmd::Button { .. } | Cmd::Wheel { .. } => self.presses_in += 1,
            Cmd::Enter { .. } | Cmd::Leave | Cmd::Disconnected => return,
        }
        if paused {
            self.off_turn += 1;
        }
    }

    /// `took` of `of` inputs went in.
    pub fn sent(&mut self, took: usize, of: usize) {
        self.taken += took as u64;
        self.refused += of.saturating_sub(took) as u64;
    }

    /// Nothing happened.
    pub fn quiet(&self) -> bool {
        *self == Tally::default()
    }

    pub fn line(&self) -> String {
        format!(
            "moves in {}, keys/buttons/wheel in {}, of them off its turn {}, moves out {}, \
             inputs taken {}, refused {}",
            self.moves_in, self.presses_in, self.off_turn, self.moves_out, self.taken, self.refused
        )
    }
}

/// Counts of input the state machine refused.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Ignored {
    /// Motion, keys, buttons or wheel while the cursor is not on this screen.
    pub outside: u64,
    /// A key or button pressed while already down (server autorepeat).
    pub repeat: u64,
    /// A key or button released while not down.
    pub unmatched: u64,
    /// A button number with no evdev mapping.
    pub unknown_button: u64,
}

/// Turns [`Cmd`]s into [`Op`]s.
///
/// Input is only injected between `Enter` and `Leave`. Keys and buttons held
/// down are remembered so `Leave` and `Disconnected` can release them.
/// Repeated presses are dropped: the compositor repeats held keys itself.
pub struct State {
    screen: Screen,
    entered: bool,
    /// Where the last `MoveTo` put the cursor since the Enter. The server
    /// sends a resting cursor's position again in case it was lost: when it
    /// was not, there is nothing to inject.
    at: Option<(i32, i32)>,
    /// See [`State::away`].
    away: bool,
    keys: BTreeSet<u32>,
    buttons: BTreeSet<u32>,
    pub ignored: Ignored,
}

impl State {
    pub fn new(screen: Screen) -> State {
        State {
            screen,
            entered: false,
            at: None,
            away: false,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            ignored: Ignored::default(),
        }
    }

    pub fn set_screen(&mut self, screen: Screen) {
        self.screen = screen;
        self.at = None;
    }

    pub fn screen(&self) -> &Screen {
        &self.screen
    }

    pub fn entered(&self) -> bool {
        self.entered
    }

    /// The cursor went over to another screen and stays where it crossed,
    /// not in use here: from a `Leave` until the next `Enter` or
    /// `Disconnected`. The injector hides it meanwhile, where it can.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn away(&self) -> bool {
        self.away
    }

    /// Moves the cursor to (x, y), unless it is there already.
    fn move_to(&mut self, x: i32, y: i32, out: &mut Vec<Op>) {
        if let Some((x, y)) = self.place(x, y) {
            out.push(Op::MoveTo {
                x: x as f32,
                y: y as f32,
            });
        }
    }

    /// Where the cursor goes for the server position (x, y), in compositor
    /// pixels, or `None` when it is there already.
    fn place(&mut self, x: i32, y: i32) -> Option<(i32, i32)> {
        let (x, y) = self.screen.map(x, y);
        if self.at == Some((x, y)) {
            return None;
        }
        self.at = Some((x, y));
        Some((x, y))
    }

    /// Forgets where the cursor was put: an injection that failed (another
    /// desktop such as a UAC prompt was active) did not put it there, so the
    /// same position sent again is injected again.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn forget_position(&mut self) {
        self.at = None;
    }

    /// [`Cmd::Motion`] on its own: where to move the cursor, `None` when
    /// nothing is to be injected (outside the screen or already there).
    pub fn motion(&mut self, x: i32, y: i32) -> Option<(i32, i32)> {
        if !self.entered {
            self.ignored.outside += 1;
            return None;
        }
        self.place(x, y)
    }

    /// Server positions that came at once, oldest first: where to move the
    /// cursor through, into `out`. The newest alone, as [`State::motion`],
    /// unless a button is held: then `most` of them, evenly spread and the
    /// newest last. Places the cursor is at already are left out.
    pub fn path(&mut self, points: &[(i32, i32)], most: usize, out: &mut Vec<(i32, i32)>) {
        out.clear();
        if !self.entered {
            self.ignored.outside += 1;
            return;
        }
        let keep = if self.held() == 0 { 1 } else { most };
        for i in spread(points.len(), keep) {
            let (x, y) = points[i];
            out.extend(self.place(x, y));
        }
    }

    /// The buttons held, one bit each (see [`button_bit`]).
    fn held(&self) -> u32 {
        self.buttons
            .iter()
            .fold(0, |held, &code| held | 1 << (code - BTN_LEFT))
    }

    fn release_all(&mut self, out: &mut Vec<Op>) {
        for code in std::mem::take(&mut self.buttons) {
            out.push(Op::Button { code, down: false });
        }
        for code in std::mem::take(&mut self.keys) {
            out.push(Op::Key { code, down: false });
        }
    }

    /// Updates held state; false when the press or release is to be dropped.
    fn press(held: &mut BTreeSet<u32>, ignored: &mut Ignored, code: u32, down: bool) -> bool {
        if down {
            if held.insert(code) {
                return true;
            }
            ignored.repeat += 1;
        } else {
            if held.remove(&code) {
                return true;
            }
            ignored.unmatched += 1;
        }
        false
    }

    pub fn handle(&mut self, cmd: Cmd, out: &mut Vec<Op>) {
        match cmd {
            Cmd::Enter { x, y } => {
                self.entered = true;
                self.away = false;
                self.at = None;
                self.move_to(x, y, out);
            }
            Cmd::Leave | Cmd::Disconnected => {
                self.away = (self.entered || self.away) && cmd == Cmd::Leave;
                self.entered = false;
                self.at = None;
                self.release_all(out);
            }
            _ if !self.entered => self.ignored.outside += 1,
            Cmd::Motion { x, y } => self.move_to(x, y, out),
            Cmd::Key { code, down } => {
                if Self::press(&mut self.keys, &mut self.ignored, code, down) {
                    out.push(Op::Key { code, down });
                }
            }
            Cmd::Button { button, down } => {
                let Some(code) = evdev_button(button) else {
                    self.ignored.unknown_button += 1;
                    return;
                };
                if Self::press(&mut self.buttons, &mut self.ignored, code, down) {
                    out.push(Op::Button { code, down });
                }
            }
            Cmd::Wheel { dx, dy } => {
                if dx != 0 || dy != 0 {
                    out.push(Op::Scroll {
                        dx,
                        dy: dy.saturating_neg(),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::WHEEL_DELTA;

    fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    fn one() -> Screen {
        Screen::new(vec![rect(0, 0, 1920, 1080)]).unwrap()
    }

    #[test]
    fn the_helper_tally_tells_motion_from_presses_and_its_turn() {
        let mut t = Tally::default();
        assert!(t.quiet());
        for c in [Cmd::Enter { x: 1, y: 1 }, Cmd::Leave, Cmd::Disconnected] {
            t.received(&c, true);
        }
        assert!(t.quiet(), "crossings are not input: {t:?}");
        t.received(&Cmd::Motion { x: 1, y: 2 }, false);
        t.received(&Cmd::Motion { x: 3, y: 4 }, true);
        t.received(
            &Cmd::Key {
                code: 30,
                down: true,
            },
            true,
        );
        t.received(
            &Cmd::Button {
                button: 1,
                down: true,
            },
            false,
        );
        t.received(&Cmd::Wheel { dx: 0, dy: 1 }, false);
        t.sent(3, 5);
        t.sent(2, 2);
        assert_eq!(
            t,
            Tally {
                moves_in: 2,
                presses_in: 3,
                off_turn: 2,
                moves_out: 0,
                taken: 5,
                refused: 2,
            }
        );
        assert!(!t.quiet());
        assert_eq!(
            t.line(),
            "moves in 2, keys/buttons/wheel in 3, of them off its turn 2, moves out 0, \
             inputs taken 5, refused 2"
        );
    }

    fn run(state: &mut State, cmds: &[Cmd]) -> Vec<Op> {
        let mut out = Vec::new();
        for c in cmds {
            state.handle(*c, &mut out);
        }
        out
    }

    #[test]
    fn bounds_union_of_regions() {
        let s = Screen::new(vec![rect(1920, 0, 1280, 1024), rect(0, 0, 1920, 1080)]).unwrap();
        assert_eq!(s.bounds(), rect(0, 0, 3200, 1080));
        let s = Screen::new(vec![rect(-1280, 200, 1280, 1024), rect(0, 0, 1920, 1080)]).unwrap();
        assert_eq!(s.bounds(), rect(-1280, 0, 3200, 1224));
        assert_eq!(
            s.to_string(),
            "3200x1224 (regions 1920x1080+0+0 1280x1024+-1280+200)"
        );
        assert_eq!(one().to_string(), "1920x1080");
        let m = |x, y, w, h| proto::Monitor { x, y, w, h };
        assert_eq!(
            s.monitors(),
            [m(1280, 0, 1920, 1080), m(0, 200, 1280, 1024)]
        );
        assert!(Screen::new(vec![rect(0, 0, 0, 10)]).is_none());
        assert!(Screen::new(Vec::new()).is_none());
    }

    #[test]
    fn map_offsets_by_bounds_and_clamps_to_nearest_region() {
        let s = Screen::new(vec![rect(-1280, 200, 1280, 1024), rect(0, 0, 1920, 1080)]).unwrap();
        assert_eq!(s.map(0, 200), (-1280, 200));
        assert_eq!(s.map(1280, 0), (0, 0));
        // Above the left monitor: the gap at the top goes to the left monitor's top edge.
        assert_eq!(s.map(100, 50), (-1180, 200));
        // Below the right monitor: onto its bottom row.
        assert_eq!(s.map(2000, 1200), (720, 1079));
        // Past every edge: the far corner.
        assert_eq!(s.map(i32::MAX, i32::MAX), (1919, 1079));
        assert_eq!(s.map(i32::MIN, i32::MIN), (-1280, 200));
        assert_eq!(one().map(1920, 1080), (1919, 1079));
        assert_eq!(one().map(-5, 7), (0, 7));
    }

    /// Writes down the motions injected through it.
    struct Moves(Vec<(i32, i32)>);

    impl MoveNow for Moves {
        fn move_now(&mut self, x: i32, y: i32) -> bool {
            self.0.push((x, y));
            true
        }
    }

    #[test]
    fn a_motion_goes_in_directly_only_while_nothing_sent_before_it_waits() {
        let (tx, rx) = cmd_channel();
        let shared = Shared::new(Moves(Vec::new()), &rx);
        assert!(shared.motion(1, 1));
        tx.send(Cmd::Leave).unwrap();
        tx.clone().send(Cmd::Disconnected).unwrap();
        assert!(!shared.motion(2, 2), "goes in behind the Leave");
        let got: Vec<Cmd> = rx.try_iter().collect();
        assert_eq!(got, [Cmd::Leave, Cmd::Disconnected]);
        assert!(!shared.motion(3, 3), "received but not applied yet");
        {
            let _applying = shared.lock();
            rx.applied(got.len());
        }
        assert!(shared.motion(4, 4));
        assert_eq!(shared.lock().0, [(1, 1), (4, 4)]);
        // A command that cannot be sent is not counted.
        drop(rx);
        assert!(tx.send(Cmd::Leave).is_err());
        assert!(shared.motion(5, 5));
    }

    #[test]
    fn an_injector_not_there_yet_queues_motion() {
        let mut none: Option<Moves> = None;
        assert!(!none.move_now(1, 1));
        let mut some = Some(Moves(Vec::new()));
        assert!(some.move_now(1, 1));
    }

    #[test]
    fn a_lone_motion_is_mapped_deduped_and_only_inside() {
        let s = Screen::new(vec![rect(-1280, 200, 1280, 1024), rect(0, 0, 1920, 1080)]).unwrap();
        let mut st = State::new(s);
        assert_eq!(st.motion(1300, 10), None);
        assert_eq!(st.ignored.outside, 1);
        let mut out = Vec::new();
        st.handle(Cmd::Enter { x: 0, y: 200 }, &mut out);
        assert_eq!(st.motion(1300, 10), Some((20, 10)));
        // The same place again (a re-send): nothing to inject.
        assert_eq!(st.motion(1300, 10), None);
        // Clamped onto the nearest region, as `handle` does.
        assert_eq!(st.motion(100, 50), Some((-1180, 200)));
        let mut via_handle = Vec::new();
        st.handle(Cmd::Motion { x: 1300, y: 10 }, &mut via_handle);
        assert_eq!(via_handle, [Op::MoveTo { x: 20.0, y: 10.0 }]);
        st.handle(Cmd::Leave, &mut out);
        assert_eq!(st.motion(1301, 10), None);
        assert_eq!(st.ignored.outside, 2);
    }

    #[test]
    fn coalesce_keeps_last_of_each_motion_run_and_order() {
        let mut cmds = vec![
            Cmd::Motion { x: 1, y: 1 },
            Cmd::Motion { x: 2, y: 2 },
            Cmd::Button {
                button: 1,
                down: true,
            },
            Cmd::Motion { x: 3, y: 3 },
            Cmd::Motion { x: 4, y: 4 },
            Cmd::Motion { x: 5, y: 5 },
            Cmd::Leave,
            Cmd::Motion { x: 6, y: 6 },
        ];
        let mut held = cmds.clone();
        let no_button = State::new(one());
        assert_eq!(coalesce(&mut cmds, &no_button, 1), 3);
        assert_eq!(
            cmds,
            vec![
                Cmd::Motion { x: 2, y: 2 },
                Cmd::Button {
                    button: 1,
                    down: true
                },
                Cmd::Motion { x: 5, y: 5 },
                Cmd::Leave,
                Cmd::Motion { x: 6, y: 6 },
            ]
        );
        let mut none = vec![Cmd::Leave];
        assert_eq!(coalesce(&mut none, &no_button, 1), 0);

        // While the button is held, as many as asked of the run, in order;
        // before it and after the Leave, only the newest.
        assert_eq!(coalesce(&mut held, &no_button, 2), 2);
        assert_eq!(
            held,
            vec![
                Cmd::Motion { x: 2, y: 2 },
                Cmd::Button {
                    button: 1,
                    down: true
                },
                Cmd::Motion { x: 3, y: 3 },
                Cmd::Motion { x: 5, y: 5 },
                Cmd::Leave,
                Cmd::Motion { x: 6, y: 6 },
            ]
        );
    }

    #[test]
    fn a_held_button_keeps_queued_motion_runs_until_it_is_let_go() {
        let m = |x| Cmd::Motion { x, y: 0 };
        let button = |button, down| Cmd::Button { button, down };
        let mut st = State::new(one());
        run(&mut st, &[Cmd::Enter { x: 0, y: 0 }, button(1, true)]);
        // Held from an earlier batch: every position, a second button down
        // and up keeps it held, the first let go ends it.
        let mut cmds = vec![
            m(1),
            m(2),
            button(3, true),
            m(3),
            m(4),
            button(3, false),
            m(5),
            m(6),
            button(1, false),
            m(7),
            m(8),
        ];
        assert_eq!(coalesce(&mut cmds, &st, 10), 1);
        assert_eq!(
            cmds,
            vec![
                m(1),
                m(2),
                button(3, true),
                m(3),
                m(4),
                button(3, false),
                m(5),
                m(6),
                button(1, false),
                m(8),
            ]
        );
        // A long run is thinned to the most asked, evenly, the newest last.
        let mut long: Vec<Cmd> = (0..13).map(m).collect();
        assert_eq!(coalesce(&mut long, &st, 4), 9);
        assert_eq!(long, vec![m(2), m(5), m(8), m(12)]);
        // A button with no evdev mapping does not count as held.
        let mut free = State::new(one());
        run(&mut free, &[Cmd::Enter { x: 0, y: 0 }]);
        let mut cmds = vec![button(9, true), m(1), m(2)];
        assert_eq!(coalesce(&mut cmds, &free, 10), 1);
        assert_eq!(cmds, vec![button(9, true), m(2)]);
    }

    #[test]
    fn spread_keeps_the_newest_and_evenly_spaced_ones_in_order() {
        let got = |n, most| spread(n, most).collect::<Vec<_>>();
        assert_eq!(got(13, 4), [2, 5, 8, 12]);
        assert_eq!(got(300, 6), [49, 99, 149, 199, 249, 299]);
        assert_eq!(got(3, 6), [0, 1, 2]);
        assert_eq!(got(5, 1), [4]);
        assert_eq!(got(5, 0), [4]);
        assert!(got(0, 3).is_empty());
    }

    #[test]
    fn the_budget_takes_as_many_positions_as_their_cost_allows() {
        let us = Duration::from_micros;
        // SendInput, a third of a millisecond each: one more.
        assert_eq!(InputCost::new(us(350)).most(), 2);
        assert_eq!(InputCost::new(us(50)).most(), 11);
        // Dearer than the budget: the newest alone.
        assert_eq!(InputCost::new(us(900)).most(), 1);
        assert_eq!(InputCost::new(Duration::ZERO).most(), 501);
        // Measured cost moves the average a 32nd of the way.
        let mut c = InputCost::new(us(350));
        c.measured(us(3 * 30), 3);
        assert_eq!(c.micros(), (350.0, 340.0));
        c.measured(us(5), 0);
        assert_eq!(c.micros(), (350.0, 340.0));
    }

    #[test]
    fn a_dear_lone_injection_does_not_keep_a_stroke_to_its_newest_position() {
        let us = Duration::from_micros;
        // A lone SendInput takes 600 µs, each input more in it 20 µs.
        let mut c = InputCost::new(us(350));
        for _ in 0..400 {
            c.measured_call(us(600), 1);
        }
        let (alone, _) = c.micros();
        assert!((alone - 600.0).abs() < 1.0, "{alone}");
        assert_eq!(c.most(), 2, "nothing measured of more inputs yet");
        // Taken as the cost of each input, the lone one would leave one.
        let mut per_input = InputCost::new(us(350));
        for _ in 0..400 {
            per_input.measured(us(600), 1);
        }
        assert_eq!(per_input.most(), 1);
        for _ in 0..400 {
            c.measured_call(us(600 + 20), 2);
            c.measured_call(us(600), 1);
        }
        let (alone, more) = c.micros();
        assert!((alone - 600.0).abs() < 1.0, "{alone}");
        assert!((more - 20.0).abs() < 1.0, "{more}");
        assert!((25..=26).contains(&c.most()), "{}", c.most());
        // Linear in the inputs: one more costs what one alone does.
        let mut linear = InputCost::new(us(350));
        for _ in 0..400 {
            linear.measured_call(us(400), 1);
            linear.measured_call(us(1200), 3);
        }
        assert_eq!(linear.most(), 2);
        // Faster than the lone one measured: no less than nothing.
        let mut c = InputCost::new(us(350));
        c.measured_call(us(100), 4);
        assert_eq!(c.micros(), (350.0, 350.0 - 350.0 / 32.0));
        c.measured_call(us(5), 0);
        assert_eq!(c.micros(), (350.0, 350.0 - 350.0 / 32.0));
    }

    #[test]
    fn a_path_is_the_newest_alone_unless_a_button_is_held() {
        let mut st = State::new(one());
        let mut out = vec![(9, 9)];
        let burst = [(1, 1), (2, 2), (2, 2), (4, 4), (5, 5)];
        st.path(&burst, 10, &mut out);
        assert!(out.is_empty());
        assert_eq!(st.ignored.outside, 1);
        run(&mut st, &[Cmd::Enter { x: 0, y: 0 }]);
        st.path(&burst, 10, &mut out);
        assert_eq!(out, [(5, 5)]);
        // Held: each, in order, a position the cursor is at already left out.
        run(
            &mut st,
            &[Cmd::Button {
                button: BUTTON_LEFT,
                down: true,
            }],
        );
        let more = [(6, 6), (7, 7), (7, 7), (9, 9), (10, 10)];
        st.path(&more, 10, &mut out);
        assert_eq!(out, [(6, 6), (7, 7), (9, 9), (10, 10)]);
        // Thinned to the most asked, the newest last.
        let long: Vec<(i32, i32)> = (11..24).map(|i| (i, 0)).collect();
        st.path(&long, 4, &mut out);
        assert_eq!(out, [(13, 0), (16, 0), (19, 0), (23, 0)]);
        // Let go: the newest alone again.
        run(
            &mut st,
            &[Cmd::Button {
                button: BUTTON_LEFT,
                down: false,
            }],
        );
        st.path(&[(30, 0), (31, 0)], 10, &mut out);
        assert_eq!(out, [(31, 0)]);
    }

    #[test]
    fn the_sender_follows_the_buttons_it_sent_down() {
        let (tx, _rx) = cmd_channel();
        let other = tx.clone();
        let button = |button, down| Cmd::Button { button, down };
        assert!(!tx.button_held());
        tx.send(button(BUTTON_LEFT, true)).unwrap();
        assert!(other.button_held());
        other.send(button(proto::BUTTON_RIGHT, true)).unwrap();
        tx.send(button(BUTTON_LEFT, false)).unwrap();
        assert!(tx.button_held());
        tx.send(button(proto::BUTTON_RIGHT, false)).unwrap();
        assert!(!tx.button_held());
        // A button with no evdev mapping is not followed.
        tx.send(button(9, true)).unwrap();
        assert!(!tx.button_held());
        for end in [Cmd::Leave, Cmd::Disconnected] {
            tx.send(button(BUTTON_LEFT, true)).unwrap();
            tx.send(end).unwrap();
            assert!(!tx.button_held());
        }
        // A plain sender follows them too; one that cannot send does not.
        let (plain, plain_rx) = mpsc::channel();
        let plain = CmdSender::from(plain);
        plain.send(button(BUTTON_LEFT, true)).unwrap();
        assert!(plain.button_held());
        drop(plain_rx);
        assert!(plain.send(button(BUTTON_LEFT, false)).is_err());
        assert!(plain.button_held());
    }

    #[test]
    fn a_position_is_injected_again_once_forgotten() {
        let mut st = State::new(one());
        run(&mut st, &[Cmd::Enter { x: 10, y: 20 }]);
        assert_eq!(st.motion(11, 21), Some((11, 21)));
        assert_eq!(st.motion(11, 21), None);
        st.forget_position();
        assert_eq!(st.motion(11, 21), Some((11, 21)));
    }

    #[test]
    fn the_cursor_is_away_from_a_leave_until_the_next_enter_or_the_end() {
        let mut st = State::new(one());
        assert!(!st.away());
        run(&mut st, &[Cmd::Leave]);
        assert!(!st.away(), "a Leave while the cursor was not here");
        run(&mut st, &[Cmd::Enter { x: 10, y: 20 }]);
        assert!(!st.away());
        run(&mut st, &[Cmd::Leave]);
        assert!(st.away());
        run(&mut st, &[Cmd::Leave]);
        assert!(st.away(), "a second Leave keeps it away");
        run(&mut st, &[Cmd::Enter { x: 1919, y: 20 }]);
        assert!(!st.away());
        run(&mut st, &[Cmd::Leave, Cmd::Enter { x: 0, y: 0 }]);
        assert!(!st.away(), "back at once");
        run(&mut st, &[Cmd::Leave, Cmd::Disconnected]);
        assert!(!st.away(), "no server holds it any more");
        run(&mut st, &[Cmd::Enter { x: 0, y: 0 }, Cmd::Disconnected]);
        assert!(!st.away());
    }

    #[test]
    fn nothing_is_injected_before_enter_or_after_leave() {
        let mut st = State::new(one());
        let out = run(
            &mut st,
            &[
                Cmd::Motion { x: 5, y: 5 },
                Cmd::Key {
                    code: 30,
                    down: true,
                },
                Cmd::Wheel { dx: 0, dy: 120 },
            ],
        );
        assert!(out.is_empty());
        assert_eq!(st.ignored.outside, 3);
        let out = run(
            &mut st,
            &[
                Cmd::Enter { x: 10, y: 20 },
                Cmd::Motion { x: 11, y: 21 },
                Cmd::Leave,
                Cmd::Motion { x: 12, y: 22 },
            ],
        );
        assert_eq!(
            out,
            vec![
                Op::MoveTo { x: 10.0, y: 20.0 },
                Op::MoveTo { x: 11.0, y: 21.0 }
            ]
        );
        assert_eq!(st.ignored.outside, 4);
        assert!(!st.entered());
    }

    #[test]
    fn a_position_sent_again_is_not_injected_again() {
        let mut st = State::new(one());
        let out = run(
            &mut st,
            &[
                Cmd::Enter { x: 10, y: 20 },
                Cmd::Motion { x: 10, y: 20 },
                Cmd::Motion { x: 11, y: 21 },
                Cmd::Motion { x: 11, y: 21 },
                // Both land on the right edge.
                Cmd::Motion { x: 1919, y: 21 },
                Cmd::Motion { x: 1930, y: 21 },
                Cmd::Leave,
                Cmd::Enter { x: 1919, y: 21 },
                Cmd::Motion { x: 1919, y: 21 },
            ],
        );
        assert_eq!(
            out,
            vec![
                Op::MoveTo { x: 10.0, y: 20.0 },
                Op::MoveTo { x: 11.0, y: 21.0 },
                Op::MoveTo { x: 1919.0, y: 21.0 },
                // An Enter always moves, wherever the cursor was left.
                Op::MoveTo { x: 1919.0, y: 21.0 },
            ]
        );
        // A new screen layout may have moved the cursor: the next position
        // goes in even when it is the same.
        let back = [Cmd::Motion { x: 11, y: 21 }];
        assert_eq!(run(&mut st, &back), vec![Op::MoveTo { x: 11.0, y: 21.0 }]);
        st.set_screen(one());
        assert_eq!(run(&mut st, &back), vec![Op::MoveTo { x: 11.0, y: 21.0 }]);
        assert_eq!(run(&mut st, &back), vec![]);
    }

    #[test]
    fn leave_and_disconnect_release_everything_held() {
        for end in [Cmd::Leave, Cmd::Disconnected] {
            let mut st = State::new(one());
            let out = run(
                &mut st,
                &[
                    Cmd::Enter { x: 0, y: 0 },
                    Cmd::Key {
                        code: 29,
                        down: true,
                    },
                    Cmd::Key {
                        code: 30,
                        down: true,
                    },
                    Cmd::Key {
                        code: 30,
                        down: false,
                    },
                    Cmd::Button {
                        button: BUTTON_LEFT,
                        down: true,
                    },
                    Cmd::Key {
                        code: 42,
                        down: true,
                    },
                    end,
                ],
            );
            assert_eq!(
                out[out.len() - 3..],
                [
                    Op::Button {
                        code: BTN_LEFT,
                        down: false
                    },
                    Op::Key {
                        code: 29,
                        down: false
                    },
                    Op::Key {
                        code: 42,
                        down: false
                    },
                ]
            );
            // Nothing left to release a second time.
            assert!(run(&mut st, &[Cmd::Leave]).is_empty());
        }
    }

    #[test]
    fn repeats_and_unmatched_releases_are_dropped() {
        let mut st = State::new(one());
        let out = run(
            &mut st,
            &[
                Cmd::Enter { x: 0, y: 0 },
                Cmd::Key {
                    code: 30,
                    down: true,
                },
                Cmd::Key {
                    code: 30,
                    down: true,
                },
                Cmd::Key {
                    code: 30,
                    down: false,
                },
                Cmd::Key {
                    code: 30,
                    down: false,
                },
                Cmd::Button {
                    button: 9,
                    down: true,
                },
            ],
        );
        assert_eq!(
            out[1..],
            [
                Op::Key {
                    code: 30,
                    down: true
                },
                Op::Key {
                    code: 30,
                    down: false
                }
            ]
        );
        assert_eq!(
            st.ignored,
            Ignored {
                outside: 0,
                repeat: 1,
                unmatched: 1,
                unknown_button: 1
            }
        );
    }

    #[test]
    fn buttons_map_to_evdev_and_wheel_flips_vertical() {
        let mut st = State::new(one());
        let mut cmds = vec![Cmd::Enter { x: 0, y: 0 }];
        for b in [
            BUTTON_LEFT,
            BUTTON_MIDDLE,
            BUTTON_RIGHT,
            BUTTON_BACK,
            BUTTON_FORWARD,
        ] {
            cmds.push(Cmd::Button {
                button: b,
                down: true,
            });
        }
        cmds.push(Cmd::Wheel {
            dx: WHEEL_DELTA,
            dy: 2 * WHEEL_DELTA,
        });
        cmds.push(Cmd::Wheel { dx: 0, dy: 0 });
        let out = run(&mut st, &cmds);
        let codes: Vec<u32> = out
            .iter()
            .filter_map(|o| match o {
                Op::Button { code, down: true } => Some(*code),
                _ => None,
            })
            .collect();
        assert_eq!(
            codes,
            [BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, BTN_EXTRA]
        );
        assert_eq!(
            out.last(),
            Some(&Op::Scroll {
                dx: WHEEL_DELTA,
                dy: -2 * WHEEL_DELTA
            })
        );
    }
}
