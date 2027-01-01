//! What to inject, independent of how: turns control and motion messages into
//! evdev-level operations, tracks held keys and buttons, and maps server
//! coordinates onto the screen regions.

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvError, RecvTimeoutError, SendError, Sender, TryIter};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use proto::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, Frac, LatePress, Motion,
    SUBPIXELS, Spot,
};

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

/// Whether the wheel turns the other way (`reverse_wheel`), read at each
/// wheel message so a change of the settings takes the next one.
static REVERSE_WHEEL: AtomicBool = AtomicBool::new(false);

pub fn set_reverse_wheel(on: bool) {
    REVERSE_WHEEL.store(on, Ordering::Relaxed);
}

pub fn reverse_wheel() -> bool {
    REVERSE_WHEEL.load(Ordering::Relaxed)
}

/// The scroll for a wheel message `(dx, dy)` (positive dy = up, as the
/// server sends it), none when it moves neither way; with `reverse` both
/// axes go the other way.
pub fn scroll_of(dx: i32, dy: i32, reverse: bool) -> Option<Op> {
    if dx == 0 && dy == 0 {
        return None;
    }
    Some(if reverse {
        Op::Scroll {
            dx: dx.saturating_neg(),
            dy,
        }
    } else {
        Op::Scroll {
            dx,
            dy: dy.saturating_neg(),
        }
    })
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

/// How far from a corner of its region [`Screen::out_of_sight`] keeps the
/// cursor, in compositor pixels.
pub const CORNER_CLEAR: i64 = 32;

/// Whether the cursor is put out of sight ([`Screen::out_of_sight`]) when it
/// leaves for another screen. Not on Windows, where a window of its own
/// hides it where it crossed (`win::Cover`).
const PUT_AWAY_ON_LEAVE: bool = cfg!(not(windows));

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

    /// Where a cursor not in use here shows the least, in compositor
    /// pixels: on the right border of the rightmost region, nearest the
    /// height `y`. A cursor image reaches right and down from its tip, so
    /// there it lies off every region but for a sliver. The corners are kept
    /// clear by [`CORNER_CLEAR`], as a cursor put there may set off what a
    /// corner does (macOS hot corners).
    pub fn out_of_sight(&self, y: i32) -> Pos {
        let right = self
            .regions
            .iter()
            .map(Rect::right)
            .max()
            .expect("a screen has at least one region");
        let r = self
            .regions
            .iter()
            .filter(|r| r.right() == right)
            .min_by_key(|r| (i64::from(y) - r.clamp(0, i64::from(y)).1).abs())
            .expect("the rightmost region is one of them");
        let (top, bottom) = (i64::from(r.y), r.bottom() - 1);
        let y = if bottom - top > 2 * CORNER_CLEAR {
            i64::from(y).clamp(top + CORNER_CLEAR, bottom - CORNER_CLEAR)
        } else {
            (top + bottom) / 2
        };
        Pos::new((right - 1) as i32, y as i32)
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

    /// [`Screen::map`] for a position with fractions: those of an axis the
    /// point was moved along to reach a region are dropped.
    pub fn place(&self, p: Pos) -> Pos {
        let (x, y) = self.map(p.x, p.y);
        if p.frac == (0, 0) {
            return Pos::new(x, y);
        }
        let kept = |at: i32, origin: i32, v: i32, f: u8| {
            if i64::from(at) == i64::from(origin) + i64::from(v) {
                f
            } else {
                0
            }
        };
        Pos {
            x,
            y,
            frac: (
                kept(x, self.bounds.x, p.x, p.frac.0),
                kept(y, self.bounds.y, p.y, p.frac.1),
            ),
        }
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

/// A position from the server, or where the cursor goes for one: whole
/// pixels, and how far past them in 1/[`SUBPIXELS`] of a pixel. A server
/// sends fractions only to a client whose injector takes them (see
/// [`MoveNow::FRACTIONS`]); elsewhere they are 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pos {
    pub x: i32,
    pub y: i32,
    pub frac: Frac,
}

impl Pos {
    /// The whole pixel (x, y).
    pub const fn new(x: i32, y: i32) -> Pos {
        Pos { x, y, frac: (0, 0) }
    }

    pub fn whole(self) -> (i32, i32) {
        (self.x, self.y)
    }

    /// Where it is, fractions and all.
    pub fn xy(self) -> (f32, f32) {
        let at = |v: i32, f: u8| v as f32 + f32::from(f) / SUBPIXELS as f32;
        (at(self.x, self.frac.0), at(self.y, self.frac.1))
    }

    /// The move of the cursor to here.
    pub fn move_to(self) -> Op {
        let (x, y) = self.xy();
        Op::MoveTo { x, y }
    }
}

impl From<(i32, i32)> for Pos {
    fn from((x, y): (i32, i32)) -> Pos {
        Pos::new(x, y)
    }
}

impl From<Pos> for (i32, i32) {
    fn from(p: Pos) -> (i32, i32) {
        p.whole()
    }
}

impl From<Pos> for Spot {
    fn from(p: Pos) -> Spot {
        Spot {
            x: p.x,
            y: p.y,
            frac: p.frac,
        }
    }
}

impl From<Motion> for Pos {
    fn from(m: Motion) -> Pos {
        Pos {
            x: m.x,
            y: m.y,
            frac: m.frac,
        }
    }
}

impl From<Spot> for Pos {
    fn from(s: Spot) -> Pos {
        Pos {
            x: s.x,
            y: s.y,
            frac: s.frac,
        }
    }
}

/// The most positions [`Order`] keeps: a quarter of a second of a fast
/// mouse, longer than a press that was lost takes to be sent again.
const RECENT_MOST: usize = 256;

/// Puts the positions of one connection, which come as datagrams, and its
/// buttons, which come on the control channel, in the order they were made.
///
/// The motion thread and the control thread share it. What it says goes in
/// has to go in before the other thread asks it again: both ask with the
/// injector locked ([`DirectMotion::motions`], [`DirectMotion::commands`]),
/// or queue what it says with it locked ([`queue_motions`]).
#[derive(Debug, Default)]
pub struct Order {
    /// The buttons down on the server, a bit each.
    buttons: u32,
    /// Between [`Order::before_button`] and [`Order::after_button`]: the
    /// motions wait for the button.
    pressing: bool,
    /// The count of the last button (see `Msg::ButtonAt`).
    count: u8,
    /// Since when motions made after the next button wait for it, one being
    /// down (see [`BUTTON_WAIT`]).
    waiting: Option<Instant>,
    /// They waited long enough: none waits for that button any more.
    gone_ahead: bool,
    /// The positions numbered below were made before the last button.
    before: u64,
    /// Of the positions made since the last button, with one down, those
    /// numbered below went in, or came too late to. The others did not, be
    /// they lost or not, and whatever else went in since.
    undrawn: u64,
    /// The newest positions from `before` on.
    recent: VecDeque<Motion>,
    /// Where the cursor was put last, `None` when it may be elsewhere.
    at: Option<Pos>,
}

/// How long the motions made after a button wait for it, when they come
/// before it and another is down: put in, they would draw the stroke on past
/// its end. It is right behind them unless it was lost and is sent again, a
/// round trip later or, at worst, a fifth of a second and more; the cursor
/// does not stand still for that.
pub const BUTTON_WAIT: Duration = Duration::from_millis(10);

impl Order {
    /// The positions of a read (oldest first, none when only time passed)
    /// that are to go in, into `path`: those made after the last button.
    pub fn moved(&mut self, read: &[Motion], path: &mut Vec<Pos>) {
        path.clear();
        for &m in read.iter().filter(|m| m.index >= self.before) {
            if self.recent.len() == RECENT_MOST {
                self.recent.pop_front();
            }
            self.recent.push_back(m);
            let ahead = self.buttons != 0 && !self.of_stroke(&m);
            if ahead && !self.gone_ahead && self.waiting.is_none() {
                self.waiting = Some(Instant::now());
            }
            if self.waiting.is_none() && !self.pressing {
                path.push(m.into());
                if !ahead {
                    self.undrawn = m.index + 1;
                }
            }
        }
        if !self.pressing && self.waiting.is_some_and(|t| t.elapsed() >= BUTTON_WAIT) {
            self.waiting = None;
            self.gone_ahead = true;
            path.extend(self.recent.back().map(|&m| Pos::from(m)));
        }
        self.at = path.last().copied().or(self.at);
    }

    /// Whether `m`, not made before the last button, was made before the
    /// next one, with a button down.
    fn of_stroke(&self, m: &Motion) -> bool {
        m.held && m.count == self.count
    }

    /// Whether motions wait for a button: [`Order::moved`] is to be asked
    /// again soon though nothing comes.
    pub fn waits(&self) -> bool {
        self.waiting.is_some()
    }

    /// Whether positions of the stroke going on did not go in that a button
    /// made after those numbered below `before` does not bring along: its
    /// trail holds but the last `trail` of them.
    pub fn lacks(&self, before: u64, trail: usize) -> bool {
        self.buttons != 0 && trail != 0 && before.saturating_sub(trail as u64) > self.undrawn
    }

    /// Before `button` goes down or up at `at`, as number `count`, after the
    /// positions numbered below `before`, the last of which are `trail`:
    /// those to go in first into `path`, the end of a stroke that did not go
    /// in yet, and `at` unless the cursor is there. No motion goes in until
    /// [`Order::after_button`].
    pub fn before_button(
        &mut self,
        (button, down, count): (u8, bool, u8),
        at: Spot,
        before: u64,
        trail: &[Spot],
        path: &mut Vec<Pos>,
    ) {
        path.clear();
        if self.buttons != 0 {
            let first = before.saturating_sub(trail.len() as u64);
            let end = (first..).zip(trail).filter(|(i, _)| *i >= self.undrawn);
            path.extend(end.map(|(_, &s)| Pos::from(s)));
        }
        let at = Pos::from(at);
        if path.last().copied().or(self.at) != Some(at) {
            path.push(at);
        }
        self.at = Some(at);
        let bit = 1 << u32::from(button).min(31);
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        self.pressing = true;
        self.count = count;
        self.waiting = None;
        self.gone_ahead = false;
        self.before = before;
        self.undrawn = before;
        self.recent.retain(|m| m.index >= before);
    }

    /// After that button: the positions made after it that came before it,
    /// into `path`. With a button still down, all those of the stroke, for
    /// the cursor to go through again; one made after the next button waits
    /// for that, which is on its way. Else the newest alone.
    pub fn after_button(&mut self, path: &mut Vec<Pos>) {
        path.clear();
        self.pressing = false;
        if self.buttons != 0 {
            let stroke = self.recent.iter().take_while(|m| self.of_stroke(m));
            path.extend(stroke.map(|&m| Pos::from(m)));
            if let Some(last) = path.len().checked_sub(1) {
                self.undrawn = self.recent[last].index + 1;
            }
            if path.len() < self.recent.len() {
                self.waiting = Some(Instant::now());
            }
        } else {
            path.extend(self.recent.back().map(|&m| Pos::from(m)));
        }
        self.at = path.last().copied().or(self.at);
    }

    /// Where the cursor was put last, as far as this knows.
    pub fn at(&self) -> Option<Pos> {
        self.at
    }

    /// The cursor entered or left: it is not where a motion put it, and the
    /// server holds no button of before.
    pub fn crossed(&mut self) {
        self.at = None;
        self.buttons = 0;
        self.waiting = None;
        self.gone_ahead = false;
    }
}

pub fn lock_order(order: &Mutex<Order>) -> MutexGuard<'_, Order> {
    order.lock().unwrap_or_else(|e| e.into_inner())
}

/// Queues what `decide` puts into `path`, for the injector thread. False
/// when that is gone.
pub fn queue_motions(
    order: &Mutex<Order>,
    cmds: &CmdSender,
    path: &mut Vec<Pos>,
    decide: &mut dyn FnMut(&mut Order, &mut Vec<Pos>),
) -> bool {
    let mut o = lock_order(order);
    decide(&mut o, path);
    path.iter().all(|&p| cmds.send(Cmd::Motion(p)).is_ok())
}

/// [`queue_motions`] for commands.
pub fn queue_commands(
    order: &Mutex<Order>,
    cmds: &CmdSender,
    now: &mut Vec<Cmd>,
    decide: &mut dyn FnMut(&mut Order, &mut Vec<Cmd>),
) -> bool {
    let mut o = lock_order(order);
    decide(&mut o, now);
    now.iter().all(|&c| cmds.send(c).is_ok())
}

/// Input from the server, as the injector receives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Enter {
        x: i32,
        y: i32,
    },
    Motion(Pos),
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
    /// The system is to look again at what is under the cursor, a button held:
    /// a move to where it is already (see `dnd::source::CursorState`).
    LookAgain,
    /// The same with no button held too: for a surface that came up under a
    /// cursor at rest to be told of it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Stir,
    /// The connection to the server ended.
    Disconnected,
    /// The input helper's connection was lost in the network, with no word
    /// of the server's that it ends. The client's other connection may have
    /// the input since, with what is held here: that stays down until the
    /// next connection says so ([`Cmd::Kept`]). Without that it is let go
    /// of, as with [`Cmd::Disconnected`], after [`LOST_FOR`] or as input
    /// comes.
    Lost,
    /// This side's turn changed (see `session::Turn`), ahead of the input
    /// the server sends after it: the input helper's injecting thread looks
    /// where the input goes at once (see [`apply_turns`]). Nothing to
    /// inject.
    Turn,
    /// The server has the input helper take all of this client's input, or
    /// ends that (`proto::HelperNote`). Nothing to inject.
    Helped(bool),
    /// The cursor is on this screen (`here`) or left it, the input going to
    /// this client's other connection; to the helper: the input comes from
    /// that one with the `Enter` that follows. Nothing to inject.
    Beside {
        here: bool,
    },
    /// The input goes to this client's other connection with what is held:
    /// it is forgotten, not let go of (`proto::HelperNote::Kept`), but for
    /// what was pressed only after that (see [`State::went_in`]).
    Kept,
    /// The other connection holds the key down, for this side to let go of
    /// (`down`), or let go of it last (`proto::HelperNote::HoldsKey`).
    HoldsKey {
        code: u32,
        down: bool,
    },
    /// [`Cmd::HoldsKey`] for a button.
    HoldsButton {
        button: u8,
        down: bool,
    },
    /// The key goes up before [`Cmd::Kept`], also where no more goes in
    /// (`proto::HelperNote::LetGo`).
    LetGo {
        code: u32,
    },
    /// What was held as the connection was lost and the server did not tell
    /// of since this side was entered again goes up: a key or a button held
    /// all the while would else go up for a moment, and a drag would end.
    Doubted,
    /// The input helper counts the keys and buttons that go in from now on
    /// (`proto::HelperNote::Word`). `on`: it goes on with the word of a
    /// helper before, `sent` of them being in (`crate::late`).
    Word {
        word: u64,
        sent: u64,
        on: bool,
    },
    /// The keys and buttons that follow were made so many ms ago, 0 as they
    /// come (see `crate::late`). The system is told: two clicks a while
    /// apart, which go in at once, are no double click.
    Ago(u32),
}

/// Drops the keys, buttons and wheel of `batch` that came before the input
/// went over to the client's other connection, from a side that hung
/// meanwhile: that one has what came since, and these are out of date.
pub fn drop_stale(batch: &mut Vec<Cmd>) {
    let Some(kept) = batch.iter().rposition(|c| *c == Cmd::Kept) else {
        return;
    };
    let mut i = 0;
    batch.retain(|c| {
        i += 1;
        i > kept || !is_input(c)
    });
}

/// Whether `c` is input of the user's, out of date once the input went over
/// to the client's other connection.
fn is_input(c: &Cmd) -> bool {
    matches!(
        c,
        Cmd::Key { .. } | Cmd::Button { .. } | Cmd::Wheel { .. } | Cmd::Motion(_)
    )
}

/// How long commands taken off the queue may be on their way in before the
/// input may have gone over to the client's other connection meanwhile: less
/// than the server takes to find that a side hangs.
pub const OVERDUE: Duration = Duration::from_millis(400);

/// How long after presses went in that late the [`Cmd::Kept`] that says so
/// may come: a side that hung as a whole has yet to read it, and to hear
/// from the server that nothing else is on the way.
const OVERDUE_KEPT: Duration = Duration::from_secs(1);

/// How long what is held stays down after a [`Cmd::Lost`]: a connection made
/// at once has said by then whether the client's other one has it.
pub const LOST_FOR: Duration = Duration::from_secs(1);

/// Applies `batch` in order with `apply`, and at each [`Cmd::Turn`] in it
/// calls `turned` between the commands before it and those after it. The
/// turns themselves are not applied.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn apply_turns(
    batch: &mut Vec<Cmd>,
    mut apply: impl FnMut(&mut Vec<Cmd>),
    mut turned: impl FnMut(),
) {
    while let Some(at) = batch.iter().position(|c| *c == Cmd::Turn) {
        let mut before: Vec<Cmd> = batch.drain(..=at).collect();
        before.pop();
        if !before.is_empty() {
            apply(&mut before);
        }
        turned();
    }
    if !batch.is_empty() {
        apply(batch);
    }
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
    /// The last connection was lost (see [`Cmd::Doubted`]).
    lost: Arc<AtomicBool>,
    went: Arc<Went>,
}

/// Counts what an injector put in of a batch that is not all in yet, so that
/// one that is slow is not taken for one that hangs.
#[derive(Debug, Clone, Default)]
pub struct Steps(Arc<AtomicU64>);

impl Steps {
    /// Puts in `n` inputs with `put`, given which, how many of them went in:
    /// the first few on their own, as `cost` has it, and then twice as many
    /// as before while that took no longer than [`STEP`], half as many when
    /// it did. Returns how many went in; it ends where not all did.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn put(
        &self,
        n: usize,
        cost: InputCost,
        mut put: impl FnMut(Range<usize>) -> usize,
    ) -> usize {
        let mut at = 0;
        let fit = STEP.as_micros() as f64 / cost.us;
        let mut most = (fit as usize).clamp(1, STEP_FIRST);
        while at < n {
            let to = n.min(at + most);
            let started = Instant::now();
            let went = put(at..to);
            self.0.fetch_add(1, Ordering::AcqRel);
            if went < to - at {
                return at + went;
            }
            at = to;
            most = if started.elapsed() <= STEP {
                most * 2
            } else {
                (most / 2).max(1)
            };
        }
        n
    }
}

/// See [`Steps::put`]. Well within what two looks at the injector are apart,
/// also where the next inputs take several times as long.
const STEP: Duration = Duration::from_millis(20);
const STEP_FIRST: usize = 8;

/// How the injector gets on with the commands sent.
#[derive(Debug, Default)]
struct Went {
    /// Commands sent and applied so far, through the queue or not.
    sent: AtomicU64,
    applied: AtomicU64,
    /// Told when more were applied (see [`CmdSender::settled`]).
    more: (Mutex<()>, Condvar),
    /// See [`Steps`].
    steps: Arc<AtomicU64>,
    /// See [`CmdSender::set_hung`].
    hung: AtomicBool,
    /// How many [`Cmd::Kept`] were queued, and how many of them the injector
    /// took off the queue.
    kept: AtomicU64,
    kept_taken: AtomicU64,
}

impl Went {
    fn applied(&self, n: usize) {
        self.applied.fetch_add(n as u64, Ordering::AcqRel);
        // Not between the look and the wait of who waits.
        drop(self.more.0.lock());
        self.more.1.notify_all();
    }
}

impl CmdSender {
    pub fn send(&self, cmd: Cmd) -> Result<(), SendError<Cmd>> {
        // Counted before it can be applied, so the count never goes below zero.
        if let Some(b) = &self.backlog {
            b.fetch_add(1, Ordering::AcqRel);
        }
        if cmd == Cmd::Kept {
            self.went.kept.fetch_add(1, Ordering::AcqRel);
        }
        self.went.sent.fetch_add(1, Ordering::AcqRel);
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

    /// Whether every command sent was applied.
    pub fn idle(&self) -> bool {
        self.backlog
            .as_ref()
            .is_none_or(|b| b.load(Ordering::Acquire) == 0)
    }

    /// Waits, up to `most`, until the commands sent before were applied, also
    /// those another thread applies itself ([`DirectMotion::commands`]);
    /// whether they were.
    pub fn settled(&self, most: Duration) -> bool {
        let sent = self.went.sent.load(Ordering::Acquire);
        // Without a count nobody tells what was applied.
        let counted = self.backlog.is_some();
        let done = || !counted || self.went.applied.load(Ordering::Acquire) >= sent;
        if done() {
            return true;
        }
        let (told, more) = &self.went.more;
        let told = told.lock().unwrap_or_else(|e| e.into_inner());
        let waited = more.wait_timeout_while(told, most, |()| !done());
        drop(waited);
        done()
    }

    /// While commands wait to be applied: how many were so far, and how many
    /// steps the injector took with them ([`Steps`]).
    pub fn waiting(&self) -> Option<u64> {
        (!self.idle()).then(|| {
            self.went.applied.load(Ordering::Acquire) + self.went.steps.load(Ordering::Acquire)
        })
    }

    /// The injector does not get on (`on`): what waits may be out of date by
    /// the time it does (see [`CmdReceiver::drop_stale`]).
    pub fn set_hung(&self, on: bool) {
        self.went.hung.store(on, Ordering::Release);
    }

    /// The server told of all that is held, on a connection made since: sends
    /// [`Cmd::Doubted`] if the one before was lost. Whether the injector runs.
    pub fn all_told(&self) -> bool {
        !self.lost.swap(false, Ordering::AcqRel) || self.send(Cmd::Doubted).is_ok()
    }

    /// Notes `cmd` as [`CmdSender::send`] does, for one applied without it.
    pub fn follow(&self, cmd: Cmd) {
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
            Cmd::HoldsButton { button, down: true } => {
                self.held
                    .fetch_or(button_bit(button).unwrap_or(0), Ordering::AcqRel);
            }
            Cmd::Leave | Cmd::Disconnected | Cmd::Lost | Cmd::Kept => {
                self.held.store(0, Ordering::Release);
                if cmd == Cmd::Lost {
                    self.lost.store(true, Ordering::Release);
                }
            }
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
            lost: Arc::default(),
            went: Arc::default(),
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
    went: Arc<Went>,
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
        self.went.applied(n);
    }

    /// [`drop_stale`] once the injector was found to hang. Call it once for
    /// each batch taken off the queue.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn drop_stale(&self, batch: &mut Vec<Cmd>) {
        let kept = batch.iter().filter(|c| **c == Cmd::Kept).count() as u64;
        self.went.kept_taken.fetch_add(kept, Ordering::AcqRel);
        if self.went.hung.load(Ordering::Acquire) {
            drop_stale(batch);
        }
    }

    /// Drops the keys, buttons, wheel and motion of `batch`, taken off the
    /// queue at `since` and about to go in, when that took so long
    /// ([`OVERDUE`]) that the input went over to the client's other
    /// connection meanwhile.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn drop_overdue(&self, batch: &mut Vec<Cmd>, since: Instant) {
        let went = &self.went;
        if since.elapsed() >= OVERDUE
            && went.kept.load(Ordering::Acquire) > went.kept_taken.load(Ordering::Acquire)
        {
            batch.retain(|c| !is_input(c));
        }
    }

    /// To tell of what goes in while a batch does.
    pub fn steps(&self) -> Steps {
        Steps(self.went.steps.clone())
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
    let went = Arc::new(Went::default());
    (
        CmdSender {
            tx,
            backlog: Some(backlog.clone()),
            held: Arc::default(),
            lost: Arc::default(),
            went: went.clone(),
        },
        CmdReceiver { rx, backlog, went },
    )
}

/// Injects a motion on the thread that received it.
///
/// Handing each motion to the injector thread costs a wakeup of that thread
/// (and a context switch) per motion, which shows in the latency tail. The
/// motion thread injects through this instead, unless commands sent before
/// the motion still wait in the queue.
pub trait DirectMotion: Send + Sync {
    /// Puts in what `decide` puts into `path`, before anything else can go
    /// in: right here when nothing sent before waits for the injector
    /// thread, queued behind it otherwise. False when the injector is gone.
    fn motions(
        &self,
        order: &Mutex<Order>,
        cmds: &CmdSender,
        path: &mut Vec<Pos>,
        decide: &mut dyn FnMut(&mut Order, &mut Vec<Pos>),
    ) -> bool;

    /// [`DirectMotion::motions`] for commands, but queued too when another
    /// thread keeps the injector for long: the control thread, which
    /// answers the server, does not get stuck with it.
    fn commands(
        &self,
        order: &Mutex<Order>,
        cmds: &CmdSender,
        now: &mut Vec<Cmd>,
        decide: &mut dyn FnMut(&mut Order, &mut Vec<Cmd>),
    ) -> bool {
        queue_commands(order, cmds, now, decide)
    }

    /// Whether what [`DirectMotion::motions`] put in goes on by itself after
    /// it returned, and all of it is done: what came of a stroke meanwhile
    /// goes in at once then, rather than after all that waits is read.
    fn idle(&self) -> bool {
        false
    }

    /// Waits until what [`DirectMotion::motions`] put in is done, where that
    /// goes on after it returned, or until `hurry`; whether it is done.
    fn settle(&self, _hurry: &dyn Fn() -> bool) -> bool {
        true
    }

    /// While the injector is at work, which piece of work that is, counted
    /// up: the same one later on is one that hangs.
    fn working(&self) -> Option<u64> {
        None
    }

    /// Whether the injector puts the cursor at fractions of a pixel (see
    /// [`MoveNow::FRACTIONS`]).
    fn fractions(&self) -> bool {
        false
    }

    /// Whether this side takes `Msg::Helper` (see
    /// [`MoveNow::HELPER_NOTES`]).
    fn helper_notes(&self) -> bool {
        false
    }

    /// See [`MoveNow::helper_settles`].
    fn helper_settles(&self) {}

    /// See [`MoveNow::own_front`].
    fn own_front(&self) -> Option<OwnFront> {
        None
    }

    /// See [`MoveNow::helper_put_in`], and for the input helper itself
    /// (`helper`) [`MoveNow::last_helper_put_in`].
    fn helper_put_in(
        &self,
        _helper: bool,
        _word: u64,
        _first: u64,
        _presses: &[LatePress],
    ) -> Option<u64> {
        None
    }
}

/// For how long a window of the user's own has been in front.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnFront {
    /// This one, with no other between.
    pub one: Duration,
    /// This one or others of the user's own, with none of an administrator's
    /// and no other desktop between.
    pub only: Duration,
}

/// What an injector does with a motion injected on the motion thread.
pub trait MoveNow: Send {
    /// The injector puts the cursor at fractions of a pixel, so the server
    /// is told to send them (see [`proto::KEEPALIVE_FRACTIONS`]). One that
    /// takes whole pixels only gets no more positions than it did before.
    const FRACTIONS: bool = false;

    /// The injector goes along with an input helper that takes all of the
    /// client's input (see [`proto::KEEPALIVE_HELPER`]).
    const HELPER_NOTES: bool = false;

    /// Waits for what the input helper of this computer is putting in, before
    /// the cursor moves here (see `crate::late`).
    fn helper_settles() {}

    /// For how long the window in front has been; `None` for one that is not
    /// the user's own, and when that is not known.
    fn own_front() -> Option<OwnFront> {
        None
    }

    /// Has the input helper of this computer that was given `word`
    /// (`proto::HelperNote::Word`) put in no more keys and buttons: up to
    /// which of `presses`, the first one number `first`, none is to go in
    /// here, `None` when that is not known (see `crate::late`).
    fn helper_put_in(_word: u64, _first: u64, _presses: &[LatePress]) -> Option<u64> {
        None
    }

    /// The same for the input helper, of the one before it or of itself on
    /// a connection before this one.
    fn last_helper_put_in(
        &mut self,
        _word: u64,
        _first: u64,
        _presses: &[LatePress],
    ) -> Option<u64> {
        None
    }

    /// Like applying `Cmd::Motion(p)` alone, without allocating; false when
    /// the injector cannot inject any more.
    fn move_now(&mut self, p: Pos) -> bool;

    /// Server positions that came at once, oldest first, moved through now
    /// in one go, as many as [`State::path`] keeps; by default the newest
    /// alone.
    fn path_now(&mut self, points: &[Pos]) -> bool {
        points.last().is_none_or(|&p| self.move_now(p))
    }

    /// Applies `cmds` as the injector thread does; false when they are left
    /// to that thread.
    fn cmds_now(&mut self, _cmds: &mut Vec<Cmd>) -> bool {
        false
    }
}

/// An injector that is not there yet queues every motion.
impl<T: MoveNow> MoveNow for Option<T> {
    const FRACTIONS: bool = T::FRACTIONS;
    const HELPER_NOTES: bool = T::HELPER_NOTES;

    fn helper_settles() {
        T::helper_settles();
    }

    fn own_front() -> Option<OwnFront> {
        T::own_front()
    }

    fn helper_put_in(word: u64, first: u64, presses: &[LatePress]) -> Option<u64> {
        T::helper_put_in(word, first, presses)
    }

    fn last_helper_put_in(&mut self, word: u64, first: u64, presses: &[LatePress]) -> Option<u64> {
        self.as_mut()?.last_helper_put_in(word, first, presses)
    }

    fn move_now(&mut self, p: Pos) -> bool {
        self.as_mut().is_some_and(|t| t.move_now(p))
    }

    fn path_now(&mut self, points: &[Pos]) -> bool {
        self.as_mut().is_some_and(|t| t.path_now(points))
    }

    fn cmds_now(&mut self, cmds: &mut Vec<Cmd>) -> bool {
        self.as_mut().is_some_and(|t| t.cmds_now(cmds))
    }
}

/// An injector shared by its own thread and the motion thread.
pub struct Shared<T> {
    inner: Mutex<T>,
    /// Held while waiting for `inner`.
    turn: Mutex<()>,
    backlog: Arc<AtomicUsize>,
    /// How many times it was locked.
    locked: AtomicU64,
    /// See [`Steps`].
    steps: Steps,
}

impl<T> Shared<T> {
    pub fn new(inner: T, rx: &CmdReceiver) -> Shared<T> {
        Shared {
            inner: Mutex::new(inner),
            turn: Mutex::new(()),
            backlog: rx.backlog(),
            locked: AtomicU64::new(0),
            steps: rx.steps(),
        }
    }

    /// Whoever waits comes before the one that lets go, should that one want
    /// it again at once: motions that come faster than they go in would keep
    /// a button out for as long as they come, a mutex not being fair.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.locked.fetch_add(1, Ordering::Relaxed);
        inner
    }

    /// [`Shared::lock`], but `None` when others keep it past [`LOCK_WAIT`].
    fn lock_soon(&self) -> Option<MutexGuard<'_, T>> {
        let mut turn = None;
        let mut since = None;
        loop {
            turn = turn.or_else(|| try_lock(&self.turn));
            if turn.is_some()
                && let Some(inner) = try_lock(&self.inner)
            {
                return Some(inner);
            }
            let waited = since.get_or_insert_with(Instant::now).elapsed();
            if waited >= LOCK_WAIT {
                return None;
            }
            if cfg!(target_os = "linux") && waited >= YIELD_FOR {
                std::thread::sleep(NAP);
            } else {
                std::thread::yield_now();
            }
        }
    }
}

/// How long the control thread waits for the injector to be free: longer
/// than an injection usually takes. What finds it kept longer goes
/// through the queue, and what comes after it too until that is empty.
const LOCK_WAIT: Duration = Duration::from_millis(1);

/// How long [`Shared::lock_soon`] only yields: about what an injection
/// takes, so that it goes on right as that ends. A realtime thread yields to
/// none of a lower priority: where the one that has the lock is of those and
/// on the same processor, it gets to run only in the naps after that.
const YIELD_FOR: Duration = Duration::from_micros(100);
const NAP: Duration = Duration::from_micros(10);

fn try_lock<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

#[cfg(test)]
impl<T: MoveNow> Shared<T> {
    /// Moves the cursor to `p` now; false when it did not, as commands sent
    /// earlier are not applied yet or the injector failed.
    pub fn motion(&self, p: Pos) -> bool {
        let mut inner = self.lock();
        self.backlog.load(Ordering::Acquire) == 0 && inner.move_now(p)
    }
}

impl<T: MoveNow> DirectMotion for Shared<T> {
    fn motions(
        &self,
        order: &Mutex<Order>,
        cmds: &CmdSender,
        path: &mut Vec<Pos>,
        decide: &mut dyn FnMut(&mut Order, &mut Vec<Pos>),
    ) -> bool {
        let mut inner = self.lock();
        {
            let mut o = lock_order(order);
            decide(&mut o, path);
            // Looked at under the lock the injector thread applies commands
            // and marks them applied under: a command sent before this
            // motion was decided on is either applied already or still
            // counted.
            if self.backlog.load(Ordering::Acquire) != 0 {
                return path.iter().all(|&p| cmds.send(Cmd::Motion(p)).is_ok());
            }
        }
        (match path[..] {
            [] => true,
            [p] => inner.move_now(p),
            _ => inner.path_now(path),
        }) || path.iter().all(|&p| cmds.send(Cmd::Motion(p)).is_ok())
    }

    fn commands(
        &self,
        order: &Mutex<Order>,
        cmds: &CmdSender,
        now: &mut Vec<Cmd>,
        decide: &mut dyn FnMut(&mut Order, &mut Vec<Cmd>),
    ) -> bool {
        // As one more, until it is in the queue or went in: another thread may
        // answer a ping meanwhile.
        cmds.went.sent.fetch_add(1, Ordering::AcqRel);
        let inner = self.lock_soon();
        let mut o = lock_order(order);
        decide(&mut o, now);
        // Queued with `order` locked: a motion decided on before is going in
        // right now, with the injector locked, or counted in the queue; one
        // decided on later finds these counted.
        let Some(mut inner) = inner.filter(|_| self.backlog.load(Ordering::Acquire) == 0) else {
            let queued = now.iter().all(|&c| cmds.send(c).is_ok());
            cmds.went.applied(1);
            return queued;
        };
        drop(o);
        now.iter().for_each(|&c| cmds.follow(c));
        let went = inner.cmds_now(now) || now.iter().all(|&c| cmds.send(c).is_ok());
        cmds.went.applied(1);
        went
    }

    fn working(&self) -> Option<u64> {
        matches!(self.inner.try_lock(), Err(TryLockError::WouldBlock))
            .then(|| self.locked.load(Ordering::Relaxed) + self.steps.0.load(Ordering::Acquire))
    }

    fn fractions(&self) -> bool {
        T::FRACTIONS
    }

    fn helper_notes(&self) -> bool {
        T::HELPER_NOTES
    }

    fn helper_settles(&self) {
        T::helper_settles();
    }

    fn own_front(&self) -> Option<OwnFront> {
        T::own_front()
    }

    fn helper_put_in(
        &self,
        helper: bool,
        word: u64,
        first: u64,
        presses: &[LatePress],
    ) -> Option<u64> {
        match helper {
            true => self.lock().last_helper_put_in(word, first, presses),
            false => T::helper_put_in(word, first, presses),
        }
    }
}

/// How much later the newest of the positions that came at once may go in,
/// while a button is held, than it would alone, with every one of them before
/// it. Half the usual gap between the moves a server sends (0.9 ms at the
/// median, measured on a wireless network): the newest is in before the next
/// one would come.
pub const STROKE_BUDGET: Duration = Duration::from_micros(500);

/// How much later the newest may go in than alone where not every position
/// fits in [`STROKE_BUDGET`] and some of them are picked to keep a stroke's
/// shape (see [`pick`]). Where each input costs more than half a millisecond
/// (`SendInput` with other programs' mouse hooks in the way), the newest
/// alone left the moves held up in one call to go in as one straight line.
/// Only as many go in as the shape takes, so this is the most, not the usual.
pub const SHAPE_BUDGET: Duration = Duration::from_millis(2);

/// How far, in pixels, the line through the positions picked to go in may
/// pass from those left out.
pub const SHAPE_TOLERANCE: f64 = 1.0;

/// After this many injections of a lone input in a row, the next stroke
/// puts two positions in at once, to measure again what one more costs
/// (see [`InputCost::keep`]): about half a second of moves.
pub const PROBE_EVERY: u32 = 500;

/// What one more position in an injection costs, measured as it goes where
/// the injection returns once done (`SendInput`, `CGEventPost`), or a figure
/// measured once where it only writes to a socket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InputCost {
    /// One more position, in µs.
    us: f64,
    /// One injection of a lone input, in µs (see [`InputCost::measured_call`]).
    alone: f64,
    /// Injections of a lone input since the last of more.
    lone: u32,
}

impl InputCost {
    pub const fn new(each: Duration) -> InputCost {
        let us = each.as_nanos() as f64 / 1000.0;
        InputCost {
            us,
            alone: us,
            lone: 0,
        }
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
    ///
    /// One more input costs no more than a lone injection, which is that
    /// input and what the injection costs besides: what one more costs is
    /// held to it. Measured after [`PROBE_EVERY`] lone ones, one more is
    /// averaged in at a quarter: what was measured of it that long ago may
    /// have changed (another program's mouse hook gone), and is seldom
    /// measured again while it stays too dear to put more in.
    ///
    /// A lone injection costs no less than each input of a larger one: once
    /// each takes longer than the mouse takes to its next move, more than
    /// one position comes every time, no lone one is measured any more, and
    /// what it cost before the button went down would hold for the whole
    /// stroke.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn measured_call(&mut self, took: Duration, inputs: usize) {
        let took = took.as_nanos() as f64 / 1000.0;
        match inputs {
            0 => {}
            1 => {
                self.alone += (took - self.alone) / 32.0;
                self.lone = self.lone.saturating_add(1);
            }
            n => {
                self.alone += (took / n as f64 - self.alone).max(0.0) / 32.0;
                let each = ((took - self.alone) / (n - 1) as f64).max(0.0);
                let weight = if self.lone >= PROBE_EVERY { 4.0 } else { 32.0 };
                self.us += (each - self.us) / weight;
                self.lone = 0;
            }
        }
        self.us = self.us.min(self.alone);
    }

    /// What one injection of a lone input and one more input cost, in µs,
    /// for the log.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn micros(&self) -> (f64, f64) {
        (self.alone, self.us)
    }

    /// How many positions of a stroke go in together: the newest and as
    /// many before it as fit in [`STROKE_BUDGET`], every one, or as fit in
    /// [`SHAPE_BUDGET`], picked. Two at least after [`PROBE_EVERY`] lone
    /// injections, so that what one more costs is measured again.
    pub fn keep(&self) -> Keep {
        let fit =
            |budget: Duration| 1 + (budget.as_nanos() as f64 / 1000.0 / self.us.max(1.0)) as usize;
        let mut all = fit(STROKE_BUDGET);
        if self.lone >= PROBE_EVERY {
            all = all.max(2);
        }
        Keep {
            all,
            most: fit(SHAPE_BUDGET).max(all),
        }
    }

    /// [`InputCost::keep`], but only as many before the newest as the shape
    /// takes, however many would fit: where the program under the cursor
    /// has to take each of them on its own, those a straight line passes by
    /// anyway hold it up for nothing. Two still go in to measure again.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn keep_shape(&self) -> Keep {
        let all = if self.lone >= PROBE_EVERY { 2 } else { 1 };
        Keep {
            all,
            most: self.keep().most.max(all),
        }
    }
}

/// How many of the positions of a stroke that came at once go in (see
/// [`pick`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keep {
    /// Up to this many came: every one.
    pub all: usize,
    /// More came: at most this many, picked to keep the shape.
    pub most: usize,
}

/// What [`pick`] did with the positions that came at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picked {
    /// No button held: the newest alone.
    Newest,
    /// Every one.
    Whole,
    /// Some, the line through them within [`SHAPE_TOLERANCE`] of the rest,
    /// unless `short`: [`Keep::most`] went in and the shape took more.
    Shape { short: bool },
}

/// Which of `points`, positions of a stroke that came at once (oldest first,
/// the cursor at `from` before them), go in: into `out`, as indices, oldest
/// first and the newest last. Every one when no more than `keep.all` came.
/// Otherwise the newest (and the first, with nowhere for the cursor yet),
/// then the one farthest from the line through those picked so far, and so
/// on until that line passes within [`SHAPE_TOLERANCE`] of every position
/// left out or `keep.most` are picked: where the stroke turns, not evenly
/// spread, and past `keep.all` only as many as its shape takes, each one
/// more holding the newest up. Where that is more than [`MANY`] and
/// [`fewest`] keeps the shape with fewer, as on a long curve, those go in.
/// Up to `keep.all` go in all the same, those past what the shape takes
/// evenly spread.
///
/// After [`LOOKS`] looks at each position it ends with those picked so far,
/// and `keep.most` go in, the others evenly spread.
pub fn pick<P: Copy + Into<(i32, i32)>>(
    from: Option<(i32, i32)>,
    points: &[P],
    keep: Keep,
    out: &mut Vec<usize>,
) -> Picked {
    pick_looks(from, points, keep, out).0
}

/// How many looks at a position [`pick`] takes at most, for each it chooses
/// from. A stroke that takes 256 of 10000 needs 13.
const LOOKS: usize = 64;

/// [`pick`], and how many looks at a position it took.
fn pick_looks<P: Copy + Into<(i32, i32)>>(
    from: Option<(i32, i32)>,
    points: &[P],
    keep: Keep,
    out: &mut Vec<usize>,
) -> (Picked, usize) {
    out.clear();
    let n = points.len();
    if n <= keep.all.max(1) {
        out.extend(0..n);
        return (Picked::Whole, 0);
    }
    let most = keep.most.max(1);
    if from.is_none() && most > 1 {
        out.push(0);
    }
    out.push(n - 1);
    let start = from.unwrap_or(points[0].into());
    let mut looks = 0;
    let mut outlines = None;
    // The farthest one left out between the pick before and pick `seg`, and
    // how far: only the two runs a new pick makes of one are looked at again.
    let mut farthest = |out: &[usize], seg: usize, looks: &mut usize| {
        let (a, lo) = match seg.checked_sub(1) {
            Some(before) => (points[out[before]].into(), out[before] + 1),
            None => (start, 0),
        };
        let hi = out[seg];
        let b = points[hi].into();
        let along = Along::new(a, b);
        if *looks > PLAIN_LOOKS * n && outlines.is_none() {
            outlines = Some(Outlines::new(points));
        }
        // Of some as far but for rounding, `off_segment` tells which it is.
        // Among many that tremble in one place most are, and it takes the
        // first.
        let same = if outlines.is_some() { 1.0 } else { 1.0 - 1e-9 };
        let (mut far, mut near) = ((0.0, 0), 0.0);
        let mut look = |i: usize| {
            let off = along.off(points[i].into());
            if off > near {
                let d = off_segment(points[i].into(), a, b);
                if d > far.0 {
                    (far, near) = ((d, i), off * same);
                }
            }
        };
        let blocks = lo.div_ceil(BLOCK)..hi / BLOCK;
        match &outlines {
            Some(o) if !blocks.is_empty() => {
                let corners = o.of(blocks.clone());
                (lo..blocks.start * BLOCK).for_each(&mut look);
                corners.iter().copied().for_each(&mut look);
                (blocks.end * BLOCK..hi).for_each(&mut look);
                *looks += corners.len() + hi - lo - blocks.len() * BLOCK;
            }
            _ => {
                (lo..hi).for_each(&mut look);
                *looks += hi - lo;
            }
        }
        far
    };
    let mut runs: Vec<(f64, usize)> = Vec::with_capacity(out.len());
    for seg in 0..out.len() {
        runs.push(farthest(out, seg, &mut looks));
    }
    loop {
        let mut most_off = (0.0, 0);
        for &run in &runs {
            if run.0 > most_off.0 {
                most_off = run;
            }
        }
        let shaped = most_off.0 <= SHAPE_TOLERANCE;
        if !shaped && out.len() < most && looks >= LOOKS * n {
            spread(out, most.min(n));
            return (Picked::Shape { short: true }, looks);
        }
        if out.len() >= most || (shaped && out.len() >= keep.all) {
            if out.len() > MANY
                && let Some(along) = fewest(from, points, out.len() - usize::from(shaped))
            {
                *out = along;
                spread(out, keep.all);
                return (Picked::Shape { short: false }, looks);
            }
            return (Picked::Shape { short: !shaped }, looks);
        }
        let next = if shaped { widest_gap(out) } else { most_off.1 };
        let at = out.partition_point(|&i| i < next);
        out.insert(at, next);
        runs.insert(at, farthest(out, at, &mut looks));
        runs[at + 1] = farthest(out, at + 1, &mut looks);
    }
}

/// The segment [`pick`] looks along.
struct Along {
    a: (f64, f64),
    b: (f64, f64),
    to: (f64, f64),
    len2: f64,
}

impl Along {
    fn new(a: (i32, i32), b: (i32, i32)) -> Along {
        let f = |(x, y): (i32, i32)| (f64::from(x), f64::from(y));
        let (a, b) = (f(a), f(b));
        let to = (b.0 - a.0, b.1 - a.1);
        let len2 = to.0 * to.0 + to.1 * to.1;
        Along { a, b, to, len2 }
    }

    /// Grows with [`off_segment`], but for rounding, and takes a fraction of
    /// the time.
    #[inline]
    fn off(&self, (x, y): (i32, i32)) -> f64 {
        let (x, y) = (f64::from(x), f64::from(y));
        let (ax, ay) = (x - self.a.0, y - self.a.1);
        let (bx, by) = (x - self.b.0, y - self.b.1);
        let along = ax * self.to.0 + ay * self.to.1;
        let across = ax * self.to.1 - ay * self.to.0;
        let scale = if self.len2 == 0.0 { 1.0 } else { self.len2 };
        if along <= 0.0 {
            (ax * ax + ay * ay) * scale
        } else if along >= self.len2 {
            (bx * bx + by * by) * scale
        } else {
            across * across
        }
    }
}

/// Of every [`BLOCK`] positions the corners of the outline round them, as
/// indices: the one farthest from any segment is one of these. Where a stroke
/// trembles in one place or goes to and fro, each pick of [`pick`] leaves
/// nearly all the others to be looked at again, which took 37 ms for 10000
/// of them, the newest waiting for that.
struct Outlines {
    corners: Vec<usize>,
    /// Where those of each block end.
    ends: Vec<usize>,
}

const BLOCK: usize = 64;
/// More looks than this for each position, and the outlines are made.
const PLAIN_LOOKS: usize = 4;

impl Outlines {
    fn new<P: Copy + Into<(i32, i32)>>(points: &[P]) -> Outlines {
        let (mut corners, mut ends) = (Vec::new(), Vec::new());
        let mut block: Vec<((i32, i32), usize)> = Vec::with_capacity(BLOCK);
        for (k, some) in points.chunks_exact(BLOCK).enumerate() {
            block.clear();
            block.extend(some.iter().zip(k * BLOCK..).map(|(&p, i)| (p.into(), i)));
            block.sort_unstable();
            block.dedup_by_key(|b| b.0);
            // Along the one side from left to right, and back along the
            // other.
            let first = corners.len();
            let mut side = |way: &mut dyn Iterator<Item = &((i32, i32), usize)>| {
                let start = corners.len();
                let mut last: Vec<(i32, i32)> = Vec::with_capacity(BLOCK);
                for &(p, i) in way {
                    while let [.., a, b] = last[..]
                        && !turns_left(a, b, p)
                    {
                        last.pop();
                        corners.pop();
                    }
                    last.push(p);
                    corners.push(i);
                }
                // The next side begins there.
                if corners.len() > start + 1 {
                    corners.pop();
                }
            };
            side(&mut block.iter());
            side(&mut block.iter().rev());
            corners[first..].sort_unstable();
            ends.push(corners.len());
        }
        Outlines { corners, ends }
    }

    /// Those of the blocks `blocks`.
    fn of(&self, blocks: std::ops::Range<usize>) -> &[usize] {
        let end = |k: usize| k.checked_sub(1).map_or(0, |k| self.ends[k]);
        &self.corners[end(blocks.start)..end(blocks.end)]
    }
}

/// Whether the way from `a` by `b` to `c` turns left there.
fn turns_left(a: (i32, i32), b: (i32, i32), c: (i32, i32)) -> bool {
    let d = |p: (i32, i32), q: (i32, i32)| (i128::from(q.0 - p.0), i128::from(q.1 - p.1));
    let (u, v) = (d(a, b), d(b, c));
    u.0 * v.1 > u.1 * v.0
}

/// So few picked, none are looked for that would be fewer: most of the
/// strokes that come a few positions at a time are done with here.
const MANY: usize = 32;

/// `points` as [`pick`] has them: from each one that goes in the farthest on
/// that the line to it passes within [`SHAPE_TOLERANCE`] of all between, as
/// indices; `None` when that takes more than `most`, or more than three looks
/// at each position to find (back and forth ever shorter). Halving the runs, as
/// [`pick`] does, a curve takes up to twice as many: 480 against 347 for the
/// 13 turns of a circle of 120 pixels a mouse made in 1.2 s at 8000 Hz.
fn fewest<P: Copy + Into<(i32, i32)>>(
    from: Option<(i32, i32)>,
    points: &[P],
    most: usize,
) -> Option<Vec<usize>> {
    use std::f64::consts::{PI, TAU};
    // Rounding must not take a line past the tolerance.
    const WITHIN: f64 = SHAPE_TOLERANCE - 1e-6;
    let mut out = Vec::new();
    let mut a = match from {
        Some(from) => from,
        None => {
            out.push(0);
            (*points.first()?).into()
        }
    };
    let mut next = out.len();
    let mut looks = 3 * points.len();
    while next < points.len() {
        if out.len() >= most {
            return None;
        }
        // The next one, and any later one no nearer than those between, in a
        // direction that passes all of them: from `turn.0` to `turn.1` of
        // `ahead`, the direction of the first out of the tolerance.
        let (mut best, mut far) = (next, 0.0);
        let mut ahead = None;
        let mut turn = (-PI, PI);
        for (i, &p) in points.iter().enumerate().skip(next) {
            looks = looks.checked_sub(1)?;
            let p: (i32, i32) = p.into();
            let (dx, dy) = (f64::from(p.0 - a.0), f64::from(p.1 - a.1));
            let d = (dx * dx + dy * dy).sqrt();
            if d > WITHIN {
                let to = dy.atan2(dx);
                let off = (to - *ahead.get_or_insert(to) + PI).rem_euclid(TAU) - PI;
                if d >= far && (turn.0..=turn.1).contains(&off) {
                    best = i;
                }
                let wide = (WITHIN / d).asin();
                turn = (turn.0.max(off - wide), turn.1.min(off + wide));
                if turn.0 > turn.1 {
                    break;
                }
                far = far.max(d);
            } else if far == 0.0 {
                best = i;
            }
        }
        out.push(best);
        a = points[best].into();
        next = best + 1;
    }
    Some(out)
}

/// Adds to those picked, evenly spread, until they are `to`.
fn spread(picked: &mut Vec<usize>, to: usize) {
    while picked.len() < to {
        let next = widest_gap(picked);
        picked.insert(picked.partition_point(|&i| i < next), next);
    }
}

/// The position halfway along the longest run of those left out between
/// the picked ones `picked` (indices, in order, the newest picked).
fn widest_gap(picked: &[usize]) -> usize {
    let mut lo = -1;
    let mut widest = (0, 0);
    for &hi in picked {
        let hi = hi as isize;
        if hi - lo > widest.0 {
            widest = (hi - lo, (lo + (hi - lo) / 2) as usize);
        }
        lo = hi;
    }
    widest.1
}

/// How far `p` is from the segment from `a` to `b`, in pixels.
pub fn off_segment(p: (i32, i32), a: (i32, i32), b: (i32, i32)) -> f64 {
    let f = |(x, y): (i32, i32)| (f64::from(x), f64::from(y));
    let ((px, py), (ax, ay), (bx, by)) = (f(p), f(a), f(b));
    let (dx, dy) = (bx - ax, by - ay);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
    };
    (px - ax - t * dx).hypot(py - ay - t * dy)
}

/// Thins every run of `Motion`s: only the newest absolute position matters,
/// unless a button is held (in `state`, then as the commands before the run
/// press and let go): then those [`pick`] keeps of the run, so a stroke
/// keeps its shape. Returns how many were dropped.
pub fn coalesce(cmds: &mut Vec<Cmd>, state: &State, keep: Keep) -> usize {
    let before = cmds.len();
    let mut held = state.held();
    let mut at = state.at.map(Pos::whole);
    let mut places = Vec::new();
    let mut picked = Vec::new();
    let mut kept = 0;
    let mut i = 0;
    while i < before {
        let run = cmds[i..]
            .iter()
            .take_while(|c| matches!(c, Cmd::Motion { .. }))
            .count();
        if run > 0 {
            let place = |c: &Cmd| match *c {
                Cmd::Motion(p) => state.screen.map(p.x, p.y),
                _ => unreachable!("a run of motions"),
            };
            picked.clear();
            if held == 0 {
                picked.push(run - 1);
            } else {
                places.clear();
                places.extend(cmds[i..i + run].iter().map(place));
                pick(at, &places, keep, &mut picked);
            }
            at = Some(place(&cmds[i + run - 1]));
            for &k in &picked {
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
            Cmd::Enter { x, y } => at = Some(state.screen.map(x, y)),
            Cmd::HoldsButton { button, down: true } => held |= button_bit(button).unwrap_or(0),
            Cmd::Leave | Cmd::Disconnected | Cmd::Lost | Cmd::Kept => {
                held = 0;
                at = None;
            }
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
            Cmd::Enter { .. }
            | Cmd::Leave
            | Cmd::Disconnected
            | Cmd::Lost
            | Cmd::Turn
            | Cmd::Helped(_)
            | Cmd::LookAgain
            | Cmd::Doubted
            | Cmd::Stir
            | Cmd::Beside { .. }
            | Cmd::Kept
            | Cmd::HoldsKey { .. }
            | Cmd::HoldsButton { .. }
            | Cmd::LetGo { .. }
            | Cmd::Word { .. }
            | Cmd::Ago(_) => return,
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
    /// was not, there is nothing to inject. A position in the same pixel
    /// with other fractions is injected.
    at: Option<Pos>,
    /// See [`State::away`].
    away: bool,
    /// Whether the cursor is put out of sight as it leaves (see
    /// [`PUT_AWAY_ON_LEAVE`]).
    put_away: bool,
    /// A button was held when the cursor last moved: a drag, which a
    /// `Leave` ends where it crossed (the server lets go of the button just
    /// before), so it is not put out of sight.
    moved_holding: bool,
    keys: BTreeSet<u32>,
    buttons: BTreeSet<u32>,
    /// The keys and buttons pressed [`OVERDUE`], evdev codes, and when the
    /// last of them went in.
    overdue: BTreeSet<u32>,
    overdue_at: Option<Instant>,
    /// See [`State::lost`].
    lost: Option<Instant>,
    /// Those held as the connection was lost that the server did not tell of
    /// since this side was entered again, until [`Cmd::Doubted`].
    doubt: BTreeSet<u32>,
    pub ignored: Ignored,
    /// Kept from path to path (see [`State::path`]).
    picked: Vec<usize>,
}

impl State {
    pub fn new(screen: Screen) -> State {
        State {
            screen,
            entered: false,
            at: None,
            away: false,
            put_away: PUT_AWAY_ON_LEAVE,
            moved_holding: false,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            overdue: BTreeSet::new(),
            overdue_at: None,
            lost: None,
            doubt: BTreeSet::new(),
            ignored: Ignored::default(),
            picked: Vec::new(),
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

    /// When what a lost connection left down ([`Cmd::Lost`]) is to be let go
    /// of, with a [`Cmd::Disconnected`]; `None` when nothing is.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn lost(&self) -> Option<Instant> {
        self.lost
    }

    /// Whether the server is yet to tell of `code`, held as the connection
    /// was lost.
    pub fn doubts(&self, code: u32) -> bool {
        self.doubt.contains(&code)
    }

    /// `code` goes up, if it is down.
    fn release(&mut self, code: u32, out: &mut Vec<Op>) {
        if self.keys.remove(&code) {
            out.push(Op::Key { code, down: false });
        } else if self.buttons.remove(&code) {
            out.push(Op::Button { code, down: false });
        }
    }

    /// The evdev keys and buttons held.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn pressed(&self) -> impl Iterator<Item = u32> + '_ {
        self.keys.iter().chain(&self.buttons).copied()
    }

    /// `batch`, taken off the queue at `since`, just went in. When that took
    /// so long ([`OVERDUE`]) that the input may have gone over to the
    /// client's other connection before, what it pressed is let go of should
    /// the [`Cmd::Kept`] of that come now: the other connection let go of it
    /// already, or presses it again as it hears that this one is back.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn went_in(&mut self, batch: &[Cmd], since: Instant) {
        if since.elapsed() < OVERDUE {
            return;
        }
        self.overdue.extend(batch.iter().filter_map(|c| match *c {
            Cmd::Key { code, down: true } => Some(code),
            Cmd::Button { button, down: true } => evdev_button(button),
            _ => None,
        }));
        self.overdue_at = Some(Instant::now());
    }

    /// What goes in is counted (see `crate::late`): the client's other
    /// connection goes on from there, and puts right what went in too late.
    /// It may have pressed that again itself.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn is_counted(&mut self) {
        self.overdue.clear();
    }

    /// The cursor went over to another screen and stays where it crossed,
    /// not in use here: from a `Leave` until the next `Enter` or
    /// `Disconnected`, or as [`Cmd::Beside`] says. The injector hides it
    /// meanwhile, where it can.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn away(&self) -> bool {
        self.away
    }

    /// Moves the cursor to `p`, unless it is there already.
    fn move_to(&mut self, p: Pos, out: &mut Vec<Op>) {
        if let Some(p) = self.place(p) {
            out.push(p.move_to());
        }
    }

    /// Where the cursor goes for the server position `p`, in compositor
    /// pixels, or `None` when it is there already.
    fn place(&mut self, p: Pos) -> Option<Pos> {
        self.moved_holding = !self.buttons.is_empty();
        let p = self.screen.place(p);
        if self.at == Some(p) {
            return None;
        }
        self.at = Some(p);
        Some(p)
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
    pub fn motion(&mut self, p: Pos) -> Option<Pos> {
        if !self.entered {
            self.ignored.outside += 1;
            return None;
        }
        self.place(p)
    }

    /// Server positions that came at once, oldest first: where to move the
    /// cursor through, into `out`. The newest alone, as [`State::motion`],
    /// unless a button is held: then those [`pick`] keeps, the newest last.
    /// Places the cursor is at already are left out.
    pub fn path(&mut self, points: &[Pos], keep: Keep, out: &mut Vec<Pos>) -> Picked {
        out.clear();
        if !self.entered {
            self.ignored.outside += 1;
            return Picked::Newest;
        }
        if self.held() == 0 {
            out.extend(points.last().and_then(|&p| self.place(p)));
            return Picked::Newest;
        }
        self.moved_holding = true;
        out.extend(points.iter().map(|&p| self.screen.place(p)));
        let mut picked = std::mem::take(&mut self.picked);
        let how = pick(self.at.map(Pos::whole), out, keep, &mut picked);
        let mut kept = 0;
        for &i in &picked {
            let p = out[i];
            if self.at != Some(p) {
                self.at = Some(p);
                out[kept] = p;
                kept += 1;
            }
        }
        out.truncate(kept);
        self.picked = picked;
        how
    }

    /// The buttons held, one bit each (see [`button_bit`]).
    pub fn held(&self) -> u32 {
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
        if let Cmd::Leave | Cmd::Disconnected | Cmd::Lost | Cmd::Kept = cmd {
            self.doubt.clear();
        }
        // Pressed anew: it was let go of meanwhile.
        let (code, held) = match cmd {
            Cmd::Key { code, down } => (Some(code), !down),
            Cmd::Button { button, down } => (evdev_button(button), !down),
            Cmd::HoldsKey { code, down } => (Some(code), down),
            Cmd::HoldsButton { button, down } => (evdev_button(button), down),
            _ => (None, true),
        };
        if self.entered
            && let Some(code) = code
            && self.doubt.remove(&code)
            && !held
        {
            self.release(code, out);
        }
        match cmd {
            Cmd::Enter { x, y } => {
                if self.lost.take().is_some() {
                    self.doubt = self.pressed().collect();
                }
                self.entered = true;
                self.away = false;
                self.at = None;
                self.move_to(Pos::new(x, y), out);
            }
            Cmd::Lost => {
                self.entered = false;
                self.away = false;
                self.at = None;
                self.moved_holding = false;
                let holds = self.pressed().next().is_some();
                let due = self.lost.take();
                self.lost = holds.then(|| due.unwrap_or_else(|| Instant::now() + LOST_FOR));
            }
            Cmd::Leave | Cmd::Disconnected => {
                self.lost = None;
                let put_away = self.put_away
                    && self.entered
                    && cmd == Cmd::Leave
                    && !self.moved_holding
                    && self.buttons.is_empty();
                let y = self.at.map_or(self.screen.bounds.y, |p| p.y);
                self.away = (self.entered || self.away) && cmd == Cmd::Leave;
                self.entered = false;
                self.at = None;
                self.moved_holding = false;
                self.release_all(out);
                if put_away {
                    out.push(self.screen.out_of_sight(y).move_to());
                }
            }
            Cmd::Turn | Cmd::Helped(_) | Cmd::Word { .. } | Cmd::Ago(_) => {}
            Cmd::Doubted => {
                for code in std::mem::take(&mut self.doubt) {
                    self.release(code, out);
                }
            }
            Cmd::Beside { here } => self.away = !self.entered && !here,
            Cmd::Kept => {
                self.lost = None;
                self.entered = false;
                self.away = false;
                self.at = None;
                self.moved_holding = false;
                let overdue = std::mem::take(&mut self.overdue);
                if self
                    .overdue_at
                    .take()
                    .is_some_and(|at| at.elapsed() < OVERDUE_KEPT)
                {
                    self.buttons.retain(|code| overdue.contains(code));
                    self.keys.retain(|code| overdue.contains(code));
                    self.release_all(out);
                }
                self.keys.clear();
                self.buttons.clear();
            }
            _ if !self.entered => self.ignored.outside += 1,
            Cmd::Motion(p) => self.move_to(p, out),
            Cmd::LookAgain => {
                let at = self.at.filter(|_| !self.buttons.is_empty());
                out.extend(at.map(Pos::move_to));
            }
            Cmd::Stir => out.extend(self.at.map(Pos::move_to)),
            Cmd::LetGo { code } => {
                if self.keys.remove(&code) {
                    out.push(Op::Key { code, down: false });
                }
            }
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
            Cmd::Wheel { dx, dy } => out.extend(scroll_of(dx, dy, reverse_wheel())),
            Cmd::HoldsKey { code, down: true } => {
                self.keys.insert(code);
            }
            Cmd::HoldsButton { button, down: true } => {
                self.buttons.extend(evdev_button(button));
            }
            // Only looked at where the system tells what is down.
            Cmd::HoldsKey { .. } | Cmd::HoldsButton { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::WHEEL_DELTA;
    use std::thread;

    fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    fn one() -> Screen {
        Screen::new(vec![rect(0, 0, 1920, 1080)]).unwrap()
    }

    #[test]
    fn what_another_thread_puts_in_itself_is_waited_for() {
        /// Takes until it is told to get on.
        struct Slow(mpsc::Sender<()>, mpsc::Receiver<()>);
        impl MoveNow for Slow {
            fn cmds_now(&mut self, _: &mut Vec<Cmd>) -> bool {
                self.0.send(()).unwrap();
                self.1.recv().unwrap();
                true
            }
            fn move_now(&mut self, _: Pos) -> bool {
                true
            }
        }
        let (tx, rx) = cmd_channel();
        let (at_it, is_at_it) = mpsc::channel();
        let (on, goes_on) = mpsc::channel();
        let shared = Shared::new(Slow(at_it, goes_on), &rx);
        let order = Mutex::new(Order::default());
        let short = Duration::from_millis(20);
        thread::scope(|s| {
            s.spawn(|| {
                let down = Cmd::Button {
                    button: 1,
                    down: true,
                };
                shared.commands(&order, &tx, &mut Vec::new(), &mut |_, now| now.push(down))
            });
            is_at_it.recv().unwrap();
            let settled = tx.settled(short);
            on.send(()).unwrap();
            assert!(!settled, "it was going in");
            assert!(tx.settled(Duration::from_secs(20)));
        });
    }

    #[test]
    fn what_was_sent_before_is_waited_for_and_no_more() {
        let (tx, rx) = cmd_channel();
        let short = Duration::from_millis(20);
        assert!(tx.settled(Duration::ZERO), "nothing was sent");
        tx.send(Cmd::Stir).unwrap();
        tx.send(Cmd::Stir).unwrap();
        assert!(!tx.settled(short));
        rx.applied(1);
        assert!(!tx.settled(short), "one of two");
        thread::scope(|s| {
            let waits = s.spawn(|| tx.settled(Duration::from_secs(20)));
            // More of them come all the while: one is always left.
            while !waits.is_finished() {
                tx.send(Cmd::Stir).unwrap();
                rx.applied(1);
                thread::sleep(Duration::from_millis(1));
            }
            assert!(waits.join().unwrap());
        });
        assert!(!tx.settled(short), "the last");
    }

    #[test]
    fn the_helper_tally_tells_motion_from_presses_and_its_turn() {
        let mut t = Tally::default();
        assert!(t.quiet());
        for c in [Cmd::Enter { x: 1, y: 1 }, Cmd::Leave, Cmd::Disconnected] {
            t.received(&c, true);
        }
        assert!(t.quiet(), "crossings are not input: {t:?}");
        t.received(&Cmd::Motion(Pos::new(1, 2)), false);
        t.received(&Cmd::Motion(Pos::new(3, 4)), true);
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

    #[test]
    fn a_cursor_moved_by_the_other_connection_is_away_once_it_left() {
        let mut st = State::new(one());
        let (here, gone) = (Cmd::Beside { here: true }, Cmd::Beside { here: false });
        assert_eq!(run(&mut st, &[Cmd::Helped(true), here]), []);
        assert!(!st.away() && !st.entered());
        assert_eq!(run(&mut st, &[gone]), []);
        assert!(st.away());
        run(&mut st, &[here]);
        assert!(!st.away());
        // The input is here: what the other one did does not count.
        run(&mut st, &[Cmd::Enter { x: 1, y: 1 }, gone]);
        assert!(!st.away() && st.entered());
        assert_eq!(st.ignored, Ignored::default());
    }

    #[test]
    fn a_queue_is_idle_once_what_was_sent_is_applied() {
        let (tx, rx) = cmd_channel();
        assert!(tx.idle());
        tx.send(Cmd::Leave).unwrap();
        assert!(!tx.idle());
        rx.applied(rx.try_iter().count());
        assert!(tx.idle());
    }

    fn run(state: &mut State, cmds: &[Cmd]) -> Vec<Op> {
        let mut out = Vec::new();
        for c in cmds {
            state.handle(*c, &mut out);
        }
        out
    }

    #[test]
    fn what_a_lost_connection_left_down_stays_until_the_next_one_tells() {
        let enter = Cmd::Enter { x: 1, y: 1 };
        let key = |down| Cmd::Key { code: 30, down };
        let left = |down| Cmd::Button {
            button: proto::BUTTON_LEFT,
            down,
        };
        let ups = [
            Op::Button {
                code: BTN_LEFT,
                down: false,
            },
            Op::Key {
                code: 30,
                down: false,
            },
        ];
        for next in [Cmd::Kept, Cmd::Leave, Cmd::Disconnected] {
            let mut state = State::new(one());
            run(&mut state, &[enter, key(true), left(true)]);
            assert_eq!(run(&mut state, &[Cmd::Lost]), []);
            let due = state.lost().unwrap();
            assert!(due <= Instant::now() + LOST_FOR && !state.entered());
            // Told again as the rest of the connection ends; input that
            // still comes of it does nothing.
            assert_eq!(run(&mut state, &[left(false), Cmd::Lost]), []);
            assert_eq!(state.lost(), Some(due));

            let got = run(&mut state, &[next]);
            assert_eq!(state.lost(), None);
            assert_eq!(state.pressed().next(), None);
            match next {
                Cmd::Kept => assert_eq!(got, []),
                // Before the cursor goes anywhere.
                _ => assert_eq!(got[..2], ups, "{next:?}"),
            }
        }
        // Nothing held: nothing to wait for.
        let mut state = State::new(one());
        run(&mut state, &[enter, key(true), key(false), Cmd::Lost]);
        assert_eq!(state.lost(), None);
    }

    /// The connection alone was lost, and this side is entered again: what is
    /// held all the while stays down, and nothing goes up twice.
    #[test]
    fn what_is_held_across_a_lost_connection_goes_up_once() {
        let enter = Cmd::Enter { x: 1, y: 1 };
        let button = proto::BUTTON_LEFT;
        let key = |code, down| Cmd::Key { code, down };
        let left = |down| Cmd::Button { button, down };
        let (key_up, left_up) = (
            |code| Op::Key { code, down: false },
            Op::Button {
                code: BTN_LEFT,
                down: false,
            },
        );
        let again = || {
            let mut state = State::new(one());
            run(
                &mut state,
                &[enter, key(17, true), key(30, true), left(true), Cmd::Lost],
            );
            let ops = run(&mut state, &[enter]);
            assert!(
                !ops.iter()
                    .any(|op| matches!(op, Op::Key { .. } | Op::Button { .. })),
                "{ops:?}"
            );
            assert!(state.doubts(17) && state.lost().is_none());
            state
        };
        // 17 and the button are held, 30 was let go of meanwhile.
        let mut state = again();
        let holds = |code, down| Cmd::HoldsKey { code, down };
        let told = [
            holds(17, true),
            Cmd::HoldsButton { button, down: true },
            holds(30, false),
        ];
        assert_eq!(run(&mut state, &told), [key_up(30)]);
        assert!(!state.doubts(17));
        assert_eq!(run(&mut state, &[key(30, false), Cmd::Doubted]), []);
        assert_eq!(run(&mut state, &[left(false)]), [left_up]);
        assert_eq!(run(&mut state, &[key(17, false)]), [key_up(17)]);
        // Its release comes as input.
        let mut state = again();
        assert_eq!(run(&mut state, &[key(30, false)]), [key_up(30)]);
        // Nothing is told of: it goes up once that is waited for.
        assert_eq!(run(&mut state, &[Cmd::Doubted]), [key_up(17), left_up]);
        assert_eq!(run(&mut state, &[Cmd::Doubted]), []);
        // Pressed anew, which Windows would take for a repeat.
        let mut state = crate::winmap::Repeating::new(again());
        let mut out = Vec::new();
        state.handle(key(30, true), &mut out);
        let down = Op::Key {
            code: 30,
            down: true,
        };
        assert_eq!(out, [key_up(30), down]);
    }

    #[test]
    fn a_change_of_turn_comes_between_the_input_before_and_after_it() {
        let key = |code| Cmd::Key { code, down: true };
        let mut batch = vec![
            key(1),
            key(2),
            Cmd::Turn,
            key(3),
            Cmd::Turn,
            Cmd::Turn,
            key(4),
        ];
        let mut seen = Vec::new();
        let turned = std::cell::Cell::new(0);
        apply_turns(
            &mut batch,
            |cmds| seen.push((turned.get(), cmds.clone())),
            || turned.set(turned.get() + 1),
        );
        assert_eq!(
            seen,
            [
                (0, vec![key(1), key(2)]),
                (1, vec![key(3)]),
                (3, vec![key(4)]),
            ]
        );
        assert_eq!(turned.get(), 3);

        // Without a turn, the batch goes as it is; a turn alone applies
        // nothing.
        for (mut batch, applied, turns) in [
            (vec![key(5)], vec![(0, vec![key(5)])], 0),
            (vec![Cmd::Turn], vec![], 1),
            (vec![], vec![], 0),
        ] {
            let mut seen = Vec::new();
            let turned = std::cell::Cell::new(0);
            apply_turns(
                &mut batch,
                |cmds| seen.push((turned.get(), cmds.clone())),
                || turned.set(turned.get() + 1),
            );
            assert_eq!(seen, applied);
            assert_eq!(turned.get(), turns);
        }
    }

    #[test]
    fn a_change_of_turn_injects_nothing_and_counts_as_no_input() {
        let mut st = State::new(one());
        assert_eq!(run(&mut st, &[Cmd::Turn]), []);
        assert_eq!(st.ignored, Ignored::default(), "not input outside");
        run(&mut st, &[Cmd::Enter { x: 5, y: 5 }]);
        assert_eq!(run(&mut st, &[Cmd::Turn]), []);
        assert!(st.entered(), "still here");
        let mut t = Tally::default();
        t.received(&Cmd::Turn, true);
        assert!(t.quiet());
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
        fn move_now(&mut self, p: Pos) -> bool {
            self.0.push(p.whole());
            true
        }

        /// Each as (-1, how many went in at once).
        fn cmds_now(&mut self, cmds: &mut Vec<Cmd>) -> bool {
            self.0.push((-1, cmds.len() as i32));
            true
        }
    }

    #[test]
    fn what_is_held_goes_from_one_side_to_the_other_without_being_let_go_of() {
        let key = |down| Cmd::Key { code: 29, down };
        let button = |down| Cmd::Button {
            button: BUTTON_LEFT,
            down,
        };
        let (tx, rx) = cmd_channel();
        let mut s = State::new(one());
        let mut run = |cmds: &[Cmd]| {
            let mut out = Vec::new();
            for &c in cmds {
                tx.send(c).unwrap();
                rx.applied(1);
                s.handle(c, &mut out);
            }
            out.retain(|o| !matches!(o, Op::MoveTo { .. }));
            (out, tx.button_held())
        };
        run(&[Cmd::Enter { x: 1, y: 1 }, key(true), button(true)]);
        assert_eq!(run(&[Cmd::Kept]), (vec![], false));
        assert_eq!(run(&[key(false), Cmd::Disconnected]), (vec![], false));
        // On the side it goes to: nothing is pressed, the releases go in.
        let holds = [
            Cmd::Enter { x: 1, y: 1 },
            Cmd::HoldsKey {
                code: 29,
                down: true,
            },
            Cmd::HoldsButton {
                button: BUTTON_LEFT,
                down: true,
            },
            Cmd::HoldsKey {
                code: 30,
                down: false,
            },
        ];
        assert_eq!(run(&holds), (vec![], true));
        let up = Op::Key {
            code: 29,
            down: false,
        };
        let left_up = Op::Button {
            code: BTN_LEFT,
            down: false,
        };
        assert_eq!(
            run(&[key(false), button(false)]),
            (vec![up, left_up], false)
        );
        // One that goes away meanwhile lets go of it too.
        run(&holds);
        assert_eq!(run(&[Cmd::Leave]).0, [left_up, up]);
    }

    #[test]
    fn an_injector_that_hung_drops_the_keys_before_the_input_went_elsewhere() {
        let key = |code| Cmd::Key { code, down: true };
        let enter = Cmd::Enter { x: 1, y: 1 };
        let (tx, rx) = cmd_channel();
        assert_eq!(tx.waiting(), None);
        let sent = [
            enter,
            key(30),
            Cmd::Wheel { dx: 0, dy: 1 },
            Cmd::Kept,
            enter,
            key(31),
        ];
        sent.iter().for_each(|&c| tx.send(c).unwrap());
        assert_eq!(tx.waiting(), Some(0));
        let mut batch = sent.to_vec();
        // It got on: a key right before is down there too.
        rx.drop_stale(&mut batch);
        assert_eq!(batch, sent);
        tx.set_hung(true);
        rx.drop_stale(&mut batch);
        assert_eq!(batch, [enter, Cmd::Kept, enter, key(31)]);
        let mut stayed = vec![enter, key(30)];
        rx.drop_stale(&mut stayed);
        assert_eq!(stayed, [enter, key(30)]);
        rx.applied(2);
        assert_eq!(tx.waiting(), Some(2));

        let shared = Shared::new(Moves(Vec::new()), &rx);
        assert_eq!(shared.working(), None);
        let first = shared.lock();
        let at = shared.working();
        assert!(at.is_some());
        drop(first);
        let _next = shared.lock();
        assert!(shared.working() > at);
    }

    #[test]
    fn a_batch_that_is_slow_to_go_in_is_seen_to_get_on() {
        let (tx, rx) = cmd_channel();
        let shared = Shared::new(Moves(Vec::new()), &rx);
        tx.send(Cmd::Leave).unwrap();
        let _at_it = shared.lock();
        let steps = rx.steps();
        let quickly = InputCost::new(Duration::from_micros(10));
        let mut seen = vec![(tx.waiting(), shared.working())];
        let mut sizes = Vec::new();
        let slow = |r: Range<usize>| {
            sizes.push(r.len());
            thread::sleep(STEP + Duration::from_millis(1));
            seen.push((tx.waiting(), shared.working()));
            r.len()
        };
        assert_eq!(steps.put(17, quickly, slow), 17);
        assert_eq!(sizes, [8, 4, 2, 1, 1, 1]);
        // The first is the look from inside the first piece.
        assert!(
            seen[1..]
                .windows(2)
                .all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1),
            "{seen:?}"
        );

        // In as few pieces as may be where it is quick, each once, in order.
        let mut next = 0;
        let mut pieces = 0;
        let quick = |r: Range<usize>| {
            assert_eq!(r.start, next);
            next = r.end;
            pieces += 1;
            r.len()
        };
        assert_eq!(steps.put(1000, quickly, quick), 1000);
        assert!(next == 1000 && pieces < 20, "{pieces}");
        // Not past what the system does not take.
        let refused = |r: Range<usize>| if r.start == 0 { 8 } else { 3 };
        assert_eq!(steps.put(20, quickly, refused), 11);
        assert_eq!(steps.put(0, quickly, |_| panic!()), 0);
        // One by one from the start where each is known to take that long.
        let mut first = None;
        let slowly = InputCost::new(STEP);
        steps.put(9, slowly, |r| {
            first.get_or_insert(r.len());
            r.len()
        });
        assert_eq!(first, Some(1));
    }

    #[test]
    fn a_press_that_went_in_after_the_input_went_elsewhere_is_let_go_of() {
        let key = |code, down| Cmd::Key { code, down };
        let button = |down| Cmd::Button {
            button: BUTTON_LEFT,
            down,
        };
        let up = |code| Op::Key { code, down: false };
        let left_up = Op::Button {
            code: BTN_LEFT,
            down: false,
        };
        let enter = Cmd::Enter { x: 1, y: 1 };
        let long_ago = Instant::now().checked_sub(OVERDUE).unwrap();
        // Ctrl was held before; A and the button were taken off the queue,
        // and went in at once or only after the input went elsewhere.
        let let_go = |since: Instant, on_time: &[Cmd], there: bool| {
            let mut s = State::new(one());
            let mut out = Vec::new();
            s.handle(enter, &mut out);
            s.handle(key(29, true), &mut out);
            let batch = [key(30, true), button(true)];
            batch.iter().for_each(|&c| s.handle(c, &mut out));
            s.went_in(&batch, since);
            on_time.iter().for_each(|&c| s.handle(c, &mut out));
            out.clear();
            if there {
                s.is_counted();
            }
            s.handle(Cmd::Kept, &mut out);
            assert_eq!(s.pressed().count(), 0);
            // Told once.
            s.handle(enter, &mut Vec::new());
            s.handle(key(30, true), &mut Vec::new());
            let mut again = Vec::new();
            s.handle(Cmd::Kept, &mut again);
            assert_eq!(again, []);
            out
        };
        assert_eq!(let_go(long_ago, &[], false), [left_up, up(30)]);
        assert_eq!(let_go(long_ago, &[key(30, false)], false), [left_up]);
        assert_eq!(let_go(Instant::now(), &[], false), []);
        // The user may hold them there by now.
        assert_eq!(let_go(long_ago, &[], true), []);
    }

    #[test]
    fn a_batch_the_input_went_past_while_it_waited_does_not_go_in() {
        let key = Cmd::Key {
            code: 30,
            down: true,
        };
        let enter = Cmd::Enter { x: 1, y: 1 };
        let late = [enter, key, Cmd::Wheel { dx: 0, dy: 1 }, Cmd::Kept];
        let long_ago = Instant::now().checked_sub(OVERDUE).unwrap();
        let (tx, rx) = cmd_channel();
        let left = |since| {
            let mut batch = late[..3].to_vec();
            rx.drop_overdue(&mut batch, since);
            batch
        };
        late[..3].iter().for_each(|&c| tx.send(c).unwrap());
        rx.drop_stale(&mut rx.try_iter().collect());
        assert_eq!(left(long_ago), late[..3], "the input is still here");
        tx.send(Cmd::Kept).unwrap();
        assert_eq!(left(Instant::now()), late[..3], "pressed before it went");
        assert_eq!(left(long_ago), [enter]);
        // What comes once that was taken off the queue goes in, however late.
        rx.drop_stale(&mut rx.try_iter().collect());
        assert_eq!(left(long_ago), late[..3]);
    }

    #[test]
    fn a_button_goes_in_directly_only_while_nothing_sent_before_it_waits() {
        let press = Cmd::Button {
            button: BUTTON_LEFT,
            down: true,
        };
        let key = Cmd::Key {
            code: 42,
            down: true,
        };
        let (tx, rx) = cmd_channel();
        let order = Mutex::new(Order::default());
        let put = |to: &dyn DirectMotion| {
            to.commands(&order, &tx, &mut Vec::new(), &mut |_, now| now.push(press))
        };
        let shared = Shared::new(Moves(Vec::new()), &rx);
        assert!(put(&shared));
        assert!(tx.button_held());
        assert!(rx.try_iter().next().is_none());
        tx.send(key).unwrap();
        assert!(put(&shared));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [key, press]);
        rx.applied(2);
        assert!(put(&shared));
        assert_eq!(shared.lock().0, [(-1, 1), (-1, 1)]);

        // One that leaves them to its thread.
        struct Queues;
        impl MoveNow for Queues {
            fn move_now(&mut self, _: Pos) -> bool {
                true
            }
        }
        assert!(put(&Shared::new(Queues, &rx)));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [press]);
        rx.applied(1);
        let queues = Shared::new(Queues, &rx);
        drop(rx);
        assert!(!put(&queues), "the injector is gone");
    }

    #[test]
    fn motions_one_after_the_other_do_not_keep_a_button_out() {
        let (_tx, rx) = cmd_channel();
        let shared = Shared::new((), &rx);
        let went_in = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _injecting = shared.lock();
                    let t = Instant::now();
                    while t.elapsed() < Duration::from_micros(400) {
                        std::hint::spin_loop();
                    }
                    went_in.fetch_add(1, Ordering::Relaxed);
                }
            });
            // How many went in while this thread waited; the median, as it
            // may not run for a while.
            let mut passed: Vec<usize> = (0..51)
                .map(|_| {
                    thread::sleep(Duration::from_millis(1));
                    let from = went_in.load(Ordering::Relaxed);
                    let _button = shared.lock();
                    went_in.load(Ordering::Relaxed) - from
                })
                .collect();
            stop.store(true, Ordering::Relaxed);
            passed.sort();
            assert!(passed[25] <= 2, "{passed:?}");
        });
    }

    #[test]
    fn a_motion_goes_in_directly_only_while_nothing_sent_before_it_waits() {
        let (tx, rx) = cmd_channel();
        let shared = Shared::new(Moves(Vec::new()), &rx);
        assert!(shared.motion(Pos::new(1, 1)));
        tx.send(Cmd::Leave).unwrap();
        tx.clone().send(Cmd::Disconnected).unwrap();
        assert!(!shared.motion(Pos::new(2, 2)), "goes in behind the Leave");
        let got: Vec<Cmd> = rx.try_iter().collect();
        assert_eq!(got, [Cmd::Leave, Cmd::Disconnected]);
        assert!(
            !shared.motion(Pos::new(3, 3)),
            "received but not applied yet"
        );
        {
            let _applying = shared.lock();
            rx.applied(got.len());
        }
        assert!(shared.motion(Pos::new(4, 4)));
        assert_eq!(shared.lock().0, [(1, 1), (4, 4)]);
        // A command that cannot be sent is not counted.
        drop(rx);
        assert!(tx.send(Cmd::Leave).is_err());
        assert!(shared.motion(Pos::new(5, 5)));
    }

    /// Position number `index`, at x = `index`, of the stroke after the
    /// first button.
    fn step(index: u64, held: bool) -> Motion {
        Motion {
            count: u8::from(held),
            seq: index as u32,
            index,
            t_us: 0,
            x: index as i32,
            y: 7,
            frac: (0, 0),
            held,
        }
    }

    fn steps(n: std::ops::Range<u64>, held: bool) -> Vec<Motion> {
        n.map(|i| step(i, held)).collect()
    }

    fn spots(n: std::ops::Range<i32>) -> Vec<Spot> {
        n.map(|x| Spot {
            x,
            y: 7,
            frac: (0, 0),
        })
        .collect()
    }

    /// What goes in, as x, for motions read, and for a button made at
    /// x = `before - 1`.
    fn taken(o: &mut Order, read: &[Motion]) -> Vec<i32> {
        let mut path = Vec::new();
        o.moved(read, &mut path);
        path.iter().map(|p| p.x).collect()
    }

    fn button(
        o: &mut Order,
        before: u64,
        trail: std::ops::Range<i32>,
        down: bool,
    ) -> (Vec<i32>, Vec<i32>) {
        let xs = |p: &[Pos]| p.iter().map(|p| p.x).collect::<Vec<_>>();
        let mut path = Vec::new();
        let at = spots(before as i32 - 1..before as i32)[0];
        let next = (BUTTON_LEFT, down, o.count + 1);
        o.before_button(next, at, before, &spots(trail), &mut path);
        let first = xs(&path);
        o.after_button(&mut path);
        (first, xs(&path))
    }

    const PRESS: bool = true;
    const RELEASE: bool = false;

    #[test]
    fn a_button_goes_in_where_it_was_made_however_the_motions_come() {
        // In order: nothing but the button goes in.
        let mut o = Order::default();
        assert_eq!(taken(&mut o, &steps(0..10, false)), Vec::from_iter(0..10));
        assert_eq!(button(&mut o, 10, 0..0, PRESS), (vec![], vec![]));

        // Ahead of its motions: it takes the cursor there, and they are
        // out of date when they come.
        let mut o = Order::default();
        taken(&mut o, &steps(0..5, false));
        assert_eq!(button(&mut o, 10, 0..0, PRESS), (vec![9], vec![]));
        assert_eq!(taken(&mut o, &steps(5..10, false)), []);
        assert_eq!(taken(&mut o, &steps(9..12, true)), [10, 11]);

        // Behind later ones: the press goes back to its place and through
        // the stroke so far, the release to its place and to the newest.
        let mut o = Order::default();
        taken(&mut o, &steps(0..10, false));
        taken(&mut o, &steps(10..14, true));
        assert_eq!(
            button(&mut o, 10, 0..0, PRESS),
            (vec![9], vec![10, 11, 12, 13])
        );
        taken(&mut o, &steps(14..16, true));
        // Those made after a release wait for it: the stroke ends in place.
        assert_eq!(taken(&mut o, &steps(16..18, false)), []);
        assert!(o.waits());
        assert_eq!(taken(&mut o, &steps(18..19, false)), []);
        assert_eq!(button(&mut o, 16, 10..16, RELEASE), (vec![], vec![18]));
        assert!(!o.waits());
        assert_eq!(taken(&mut o, &steps(19..20, false)), [19]);
    }

    #[test]
    fn a_release_lacks_what_neither_it_nor_the_motions_brought() {
        let mut o = Order::default();
        taken(&mut o, &steps(0..3, false));
        assert!(!o.lacks(9, 2), "no button down");
        button(&mut o, 3, 0..0, PRESS);
        taken(&mut o, &steps(3..5, true));
        assert!(!o.lacks(9, 4), "5 to 8 are in its trail");
        assert!(o.lacks(9, 3));
        assert!(!o.lacks(9, 0), "from a server that sends no strokes");
        taken(&mut o, &steps(5..6, true));
        assert!(!o.lacks(9, 3));
    }

    #[test]
    fn a_press_held_up_past_its_release_stops_at_the_end_of_the_stroke() {
        let mut o = Order::default();
        taken(&mut o, &steps(0..3, false));
        taken(&mut o, &steps(3..6, true));
        taken(&mut o, &steps(6..9, false));
        assert_eq!(button(&mut o, 3, 0..0, PRESS), (vec![2], vec![3, 4, 5]));
        assert_eq!(button(&mut o, 6, 3..6, RELEASE), (vec![], vec![8]));
    }

    #[test]
    fn a_release_brings_the_end_of_the_stroke_that_was_lost() {
        let mut o = Order::default();
        taken(&mut o, &steps(0..3, false));
        button(&mut o, 3, 0..0, PRESS);
        taken(&mut o, &steps(3..6, true));
        assert_eq!(
            button(&mut o, 12, 4..12, RELEASE),
            (vec![6, 7, 8, 9, 10, 11], vec![])
        );
        // A press brings nothing before it: no button was held there.
        assert_eq!(taken(&mut o, &steps(10..14, false)), [12, 13]);
        assert_eq!(button(&mut o, 20, 14..20, PRESS), (vec![19], vec![]));
    }

    #[test]
    fn the_end_of_a_stroke_goes_in_though_a_later_motion_came_first() {
        for gone_ahead in [false, true] {
            let mut o = Order::default();
            taken(&mut o, &steps(0..3, false));
            button(&mut o, 3, 0..0, PRESS);
            assert_eq!(taken(&mut o, &steps(3..6, true)), [3, 4, 5]);
            // 6 to 9 are lost; 10 was made after the release.
            assert_eq!(taken(&mut o, &steps(10..11, false)), []);
            if gone_ahead {
                o.waiting = Instant::now().checked_sub(BUTTON_WAIT);
                assert_eq!(taken(&mut o, &[]), [10]);
            }
            assert_eq!(
                button(&mut o, 10, 3..10, RELEASE),
                (vec![6, 7, 8, 9], vec![10]),
                "gone ahead: {gone_ahead}"
            );
        }
    }

    #[test]
    fn a_stroke_does_not_run_on_into_the_next_one() {
        let next = |n: std::ops::Range<u64>, count| {
            Vec::from_iter(steps(n, true).into_iter().map(|m| Motion { count, ..m }))
        };
        // Let go and pressed again on the spot: the motions of the second
        // stroke come before both buttons.
        let mut o = Order::default();
        button(&mut o, 3, 0..0, PRESS);
        assert_eq!(taken(&mut o, &steps(3..5, true)), [3, 4]);
        assert_eq!(taken(&mut o, &next(5..7, 3)), []);
        assert!(o.waits());
        assert_eq!(button(&mut o, 5, 3..5, RELEASE), (vec![], vec![6]));
        assert_eq!(button(&mut o, 5, 0..0, PRESS), (vec![4], vec![5, 6]));
        assert_eq!(taken(&mut o, &next(7..8, 3)), [7]);
        // Another button goes down meanwhile: the same.
        assert_eq!(taken(&mut o, &next(9..10, 4)), []);
        let at = spots(8..9)[0];
        let mut path = Vec::new();
        o.before_button((3, true, 4), at, 9, &spots(5..9), &mut path);
        assert_eq!(path, [Pos::from(at)]);
        o.after_button(&mut path);
        assert_eq!(path, [Pos::new(9, 7)]);
        assert_eq!(button(&mut o, 11, 5..11, RELEASE), (vec![10], vec![]));
    }

    #[test]
    fn a_button_after_a_crossing_puts_the_cursor_in_its_place_again() {
        let mut o = Order::default();
        taken(&mut o, &steps(0..3, false));
        o.crossed();
        assert_eq!(button(&mut o, 3, 0..0, PRESS), (vec![2], vec![]));
        assert_eq!(o.at, Some(Pos::new(2, 7)));
    }

    #[test]
    fn a_release_that_does_not_come_holds_the_cursor_up_only_for_a_moment() {
        let mut o = Order::default();
        button(&mut o, 1, 0..0, PRESS);
        assert_eq!(taken(&mut o, &steps(1..3, true)), [1, 2]);
        assert_eq!(taken(&mut o, &steps(3..5, false)), []);
        o.waiting = Instant::now().checked_sub(BUTTON_WAIT);
        assert_eq!(taken(&mut o, &[]), [4], "the newest, with nothing read");
        assert!(!o.waits());
        assert_eq!(taken(&mut o, &steps(5..7, false)), [5, 6]);
        // It ends the stroke in its place all the same.
        assert_eq!(button(&mut o, 3, 1..3, RELEASE), (vec![2], vec![6]));
        assert_eq!(taken(&mut o, &steps(7..8, false)), [7]);
        // The next one is waited for again.
        button(&mut o, 8, 0..0, PRESS);
        assert_eq!(taken(&mut o, &steps(8..9, false)), []);
        // Not once the cursor left.
        o.crossed();
        assert_eq!(taken(&mut o, &steps(9..10, false)), [9]);
    }

    #[test]
    fn no_motion_goes_in_between_a_button_and_its_place() {
        let mut o = Order::default();
        let mut path = Vec::new();
        o.before_button((BUTTON_LEFT, true, 1), spots(0..1)[0], 1, &[], &mut path);
        assert_eq!(path, [Pos::new(0, 7)]);
        assert_eq!(taken(&mut o, &steps(1..3, true)), []);
        o.after_button(&mut path);
        assert_eq!(path, [Pos::new(1, 7), Pos::new(2, 7)]);
        assert_eq!(taken(&mut o, &steps(3..4, true)), [3]);
    }

    /// An injector that takes `0` for each call, and writes down what went
    /// in: a motion as its x, a button as -1 (down) or -2 (up).
    struct Slow(Duration, Vec<i32>);

    impl Slow {
        fn take(&mut self) {
            let t = Instant::now();
            while t.elapsed() < self.0 {
                std::hint::spin_loop();
            }
        }
    }

    impl MoveNow for Slow {
        fn move_now(&mut self, p: Pos) -> bool {
            self.path_now(&[p])
        }

        fn path_now(&mut self, points: &[Pos]) -> bool {
            self.take();
            self.1.extend(points.iter().map(|p| p.x));
            true
        }

        fn cmds_now(&mut self, cmds: &mut Vec<Cmd>) -> bool {
            self.take();
            self.1.extend(cmds.iter().map(|c| match c {
                Cmd::Motion(p) => p.x,
                Cmd::Button { down: true, .. } => -1,
                _ => -2,
            }));
            true
        }
    }

    #[test]
    fn buttons_and_strokes_are_whole_though_each_injection_takes_long() {
        // The longest one has buttons go through the queue.
        for (slow, held_for) in [(0, 7), (100, 7), (400, 7), (100, 1), (1500, 7)] {
            let (tx, rx) = cmd_channel();
            let slow = Duration::from_micros(slow);
            let shared = Shared::new(Slow(slow, Vec::new()), &rx);
            let order = Mutex::new(Order::default());
            const BUTTONS: u64 = 200;
            let last = BUTTONS * held_for;
            let held = |i: u64| i / held_for % 2 == 1;
            let (made, done) = (std::sync::atomic::AtomicU64::new(0), AtomicUsize::new(0));
            // The positions up to the last button that went in.
            let pressed = std::sync::atomic::AtomicU64::new(0);
            let wait = |n: u64| {
                while made.load(Ordering::Acquire) < n {
                    std::hint::spin_loop();
                }
            };
            thread::scope(|s| {
                let (shared, over) = (&shared, &done);
                s.spawn(move || {
                    while over.load(Ordering::Acquire) < 2 || rx.backlog.load(Ordering::Acquire) > 0
                    {
                        let Ok(c) = rx.recv_timeout(Duration::from_millis(5)) else {
                            continue;
                        };
                        let mut queued = Vec::from_iter([c].into_iter().chain(rx.try_iter()));
                        let mut inner = shared.lock();
                        inner.cmds_now(&mut queued);
                        rx.applied(queued.len());
                    }
                });
                s.spawn(|| {
                    let start = Instant::now();
                    for i in 0..last {
                        // A thread that does not run for a while does not
                        // get more behind than `Order` keeps.
                        while start.elapsed() < Duration::from_micros(150) * i as u32
                            || i > pressed.load(Ordering::Acquire) + 100
                        {
                            thread::yield_now();
                        }
                        made.store(i + 1, Ordering::Release);
                    }
                });
                s.spawn(|| {
                    let mut path = Vec::new();
                    let mut from = 0;
                    while from < last {
                        wait(from + 1);
                        let to = made.load(Ordering::Acquire);
                        let read = Vec::from_iter((from..to).map(|i| Motion {
                            count: (i / held_for) as u8 % proto::BUTTON_COUNTS,
                            ..step(i, held(i))
                        }));
                        from = to;
                        assert!(shared.motions(&order, &tx, &mut path, &mut |o, path| {
                            o.moved(&read, path)
                        }));
                    }
                    done.fetch_add(1, Ordering::AcqRel);
                });
                s.spawn(|| {
                    let (mut now, mut path) = (Vec::new(), Vec::new());
                    for n in 1..=BUTTONS {
                        let before = n * held_for;
                        // Made right after its place, as that is taken.
                        wait(before);
                        let down = n % 2 == 1;
                        let start = if down { before } else { before - held_for };
                        let trail = spots(start as i32..before as i32);
                        let at = spots(before as i32 - 1..before as i32)[0];
                        let button = (BUTTON_LEFT, down, n as u8 % proto::BUTTON_COUNTS);
                        assert!(shared.commands(&order, &tx, &mut now, &mut |o, now| {
                            now.clear();
                            o.before_button(button, at, before, &trail, &mut path);
                            now.extend(path.iter().map(|&p| Cmd::Motion(p)));
                            now.push(Cmd::Button {
                                button: BUTTON_LEFT,
                                down,
                            });
                            o.after_button(&mut path);
                            now.extend(path.iter().map(|&p| Cmd::Motion(p)));
                        }));
                        pressed.store(before, Ordering::Release);
                    }
                    done.fetch_add(1, Ordering::AcqRel);
                });
            });
            let got = std::mem::take(&mut shared.lock().1);
            let (mut at, mut buttons, mut stroke) = (0, 0, Vec::new());
            for x in got {
                if x >= 0 {
                    at = x;
                    stroke.push(x);
                    continue;
                }
                buttons += 1;
                let place = (buttons * held_for) as i32 - 1;
                assert_eq!(at, place, "button {buttons}, {slow:?}");
                if x == -2 {
                    // More only where this thread did not run for as long as
                    // `BUTTON_WAIT`.
                    let mut went = stroke.iter();
                    let whole =
                        (place - held_for as i32 + 1..=place).all(|x| went.any(|&w| w == x));
                    assert!(whole, "to button {buttons}, {slow:?}: {stroke:?}");
                }
                stroke.clear();
            }
            assert_eq!(buttons, BUTTONS);
        }
    }

    #[test]
    fn a_button_is_queued_behind_an_injection_that_takes_long() {
        let (tx, rx) = cmd_channel();
        let shared = Shared::new(Slow(Duration::ZERO, Vec::new()), &rx);
        let order = Mutex::new(Order::default());
        let press = |now: &mut Vec<Cmd>, x: i32| {
            let c = Cmd::Button {
                button: BUTTON_LEFT,
                down: true,
            };
            let start = Instant::now();
            assert!(shared.commands(&order, &tx, now, &mut |_, now| {
                now.clear();
                now.extend([Cmd::Motion(Pos::new(x, 7)), c]);
            }));
            start.elapsed()
        };
        let mut now = Vec::new();
        let (stuck_tx, stuck) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        thread::scope(|s| {
            let shared = &shared;
            s.spawn(move || {
                let _kept = shared.lock();
                stuck_tx.send(()).unwrap();
                go_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            });
            stuck.recv().unwrap();
            let took = press(&mut now, 1);
            assert!(took < Duration::from_secs(5), "{took:?}");
            go.send(()).unwrap();
        });
        // What comes after it stays behind it, motions too.
        press(&mut now, 2);
        assert!(
            shared.motions(&order, &tx, &mut Vec::new(), &mut |_, path| {
                path.push(Pos::new(3, 7));
            })
        );
        assert_eq!(shared.lock().1, []);
        let mut queued = Vec::from_iter(rx.try_iter());
        {
            let mut inner = shared.lock();
            inner.cmds_now(&mut queued);
            rx.applied(queued.len());
        }
        press(&mut now, 4);
        assert_eq!(shared.lock().1, [1, -1, 2, -1, 3, 4, -1]);
    }

    #[test]
    fn the_positions_kept_for_a_late_press_are_bounded() {
        let mut o = Order::default();
        let n = RECENT_MOST as u64 + 50;
        taken(&mut o, &steps(0..n, true));
        let (_, after) = button(&mut o, 1, 0..0, PRESS);
        assert_eq!(after.len(), RECENT_MOST);
        assert_eq!(after.last(), Some(&(n as i32 - 1)));
    }

    #[test]
    fn a_position_keeps_its_fractions_unless_moved_onto_a_region() {
        let s = Screen::new(vec![rect(-1280, 200, 1280, 1024), rect(0, 0, 1920, 1080)]).unwrap();
        let f = |x, y, frac| Pos { x, y, frac };
        assert_eq!(s.place(f(1300, 10, (128, 64))), f(20, 10, (128, 64)));
        // Moved down onto the left monitor's top edge: across kept.
        assert_eq!(s.place(f(100, 50, (128, 64))), f(-1180, 200, (128, 0)));
        assert_eq!(one().place(f(1920, 1080, (1, 1))), f(1919, 1079, (0, 0)));
        assert_eq!(s.place(Pos::new(1300, 10)), Pos::new(20, 10));
    }

    #[test]
    fn another_fraction_of_the_same_pixel_goes_in() {
        let f = |x, y, frac| Pos { x, y, frac };
        let mut st = State::new(one());
        run(&mut st, &[Cmd::Enter { x: 0, y: 0 }]);
        assert_eq!(st.motion(f(10, 10, (128, 0))), Some(f(10, 10, (128, 0))));
        assert_eq!(st.motion(f(10, 10, (128, 0))), None, "a re-send");
        assert_eq!(st.motion(f(10, 10, (192, 0))), Some(f(10, 10, (192, 0))));
        assert_eq!(st.motion(Pos::new(10, 10)), Some(Pos::new(10, 10)));
        let mut out = Vec::new();
        st.handle(Cmd::Motion(f(11, 12, (64, 128))), &mut out);
        assert_eq!(out, [Op::MoveTo { x: 11.25, y: 12.5 }]);
        // Whole positions go to whole pixels, as before.
        assert_eq!(Pos::new(-3, 7).move_to(), Op::MoveTo { x: -3.0, y: 7.0 });
        // With a button held the fractions stay through the picking.
        run(
            &mut st,
            &[Cmd::Button {
                button: BUTTON_LEFT,
                down: true,
            }],
        );
        let stroke = [f(20, 0, (1, 0)), f(20, 0, (2, 0)), f(21, 0, (0, 0))];
        let mut places = Vec::new();
        assert_eq!(st.path(&stroke, keep(10, 10), &mut places), Picked::Whole);
        assert_eq!(places, stroke);
    }

    #[test]
    fn only_an_injector_that_takes_fractions_asks_for_them() {
        struct Fine;
        impl MoveNow for Fine {
            const FRACTIONS: bool = true;
            fn move_now(&mut self, _: Pos) -> bool {
                true
            }
        }
        let (_tx, rx) = cmd_channel();
        assert!(!Shared::new(Moves(Vec::new()), &rx).fractions());
        assert!(Shared::new(Fine, &rx).fractions());
        assert!(Shared::new(None::<Fine>, &rx).fractions());
    }

    #[test]
    fn an_injector_not_there_yet_queues_motion() {
        let mut none: Option<Moves> = None;
        assert!(!none.move_now(Pos::new(1, 1)));
        let mut some = Some(Moves(Vec::new()));
        assert!(some.move_now(Pos::new(1, 1)));
    }

    #[test]
    fn looking_again_moves_to_where_the_cursor_is_and_only_with_a_button_held() {
        let mut st = State::new(one());
        let mut out = Vec::new();
        let again = |st: &mut State| {
            let mut out = Vec::new();
            st.handle(Cmd::LookAgain, &mut out);
            out
        };
        let press = |down| Cmd::Button {
            button: BUTTON_LEFT,
            down,
        };
        assert_eq!(again(&mut st), [], "not here");
        st.handle(Cmd::Enter { x: 9, y: 9 }, &mut out);
        assert_eq!(again(&mut st), [], "no button");
        st.handle(press(true), &mut out);
        st.handle(Cmd::Motion(Pos::new(0, 40)), &mut out);
        let at = |x, y| [Pos::new(x, y).move_to()];
        assert_eq!(again(&mut st), at(0, 40));
        // The user's moves went on meanwhile, one of them past the queue: it
        // takes none of them back.
        assert_eq!(st.motion(Pos::new(3, 41)), Some(Pos::new(3, 41)));
        assert_eq!(again(&mut st), at(3, 41));
        assert_eq!(st.motion(Pos::new(3, 41)), None, "it is there still");
        st.handle(press(false), &mut out);
        assert_eq!(again(&mut st), [], "let go of");
        st.handle(press(true), &mut out);
        st.handle(Cmd::Leave, &mut out);
        assert_eq!(again(&mut st), [], "gone over");
    }

    #[test]
    fn stirring_moves_to_where_the_cursor_is_with_no_button_held_too() {
        let mut st = State::new(one());
        let stir = |st: &mut State| {
            let mut out = Vec::new();
            st.handle(Cmd::Stir, &mut out);
            out
        };
        assert_eq!(stir(&mut st), [], "not here");
        st.handle(Cmd::Enter { x: 9, y: 9 }, &mut Vec::new());
        assert_eq!(stir(&mut st), [Pos::new(9, 9).move_to()]);
        st.handle(Cmd::Leave, &mut Vec::new());
        assert_eq!(stir(&mut st), [], "gone over");
    }

    #[test]
    fn a_lone_motion_is_mapped_deduped_and_only_inside() {
        let s = Screen::new(vec![rect(-1280, 200, 1280, 1024), rect(0, 0, 1920, 1080)]).unwrap();
        let mut st = State::new(s);
        assert_eq!(st.motion(Pos::new(1300, 10)), None);
        assert_eq!(st.ignored.outside, 1);
        let mut out = Vec::new();
        st.handle(Cmd::Enter { x: 0, y: 200 }, &mut out);
        assert_eq!(st.motion(Pos::new(1300, 10)), Some(Pos::new(20, 10)));
        // The same place again (a re-send): nothing to inject.
        assert_eq!(st.motion(Pos::new(1300, 10)), None);
        // Clamped onto the nearest region, as `handle` does.
        assert_eq!(st.motion(Pos::new(100, 50)), Some(Pos::new(-1180, 200)));
        let mut via_handle = Vec::new();
        st.handle(Cmd::Motion(Pos::new(1300, 10)), &mut via_handle);
        assert_eq!(via_handle, [Op::MoveTo { x: 20.0, y: 10.0 }]);
        st.handle(Cmd::Leave, &mut out);
        assert_eq!(st.motion(Pos::new(1301, 10)), None);
        assert_eq!(st.ignored.outside, 2);
    }

    #[test]
    fn coalesce_keeps_last_of_each_motion_run_and_order() {
        let mut cmds = vec![
            Cmd::Motion(Pos::new(1, 1)),
            Cmd::Motion(Pos::new(2, 2)),
            Cmd::Button {
                button: 1,
                down: true,
            },
            Cmd::Motion(Pos::new(3, 3)),
            Cmd::Motion(Pos::new(4, 4)),
            Cmd::Motion(Pos::new(5, 5)),
            Cmd::Leave,
            Cmd::Motion(Pos::new(6, 6)),
        ];
        let mut held = cmds.clone();
        let no_button = State::new(one());
        assert_eq!(coalesce(&mut cmds, &no_button, keep(1, 1)), 3);
        assert_eq!(
            cmds,
            vec![
                Cmd::Motion(Pos::new(2, 2)),
                Cmd::Button {
                    button: 1,
                    down: true
                },
                Cmd::Motion(Pos::new(5, 5)),
                Cmd::Leave,
                Cmd::Motion(Pos::new(6, 6)),
            ]
        );
        let mut none = vec![Cmd::Leave];
        assert_eq!(coalesce(&mut none, &no_button, keep(1, 1)), 0);

        // While the button is held, every one of the run that fits, in
        // order; before it and after the Leave, only the newest.
        assert_eq!(coalesce(&mut held, &no_button, keep(3, 3)), 1);
        assert_eq!(
            held,
            vec![
                Cmd::Motion(Pos::new(2, 2)),
                Cmd::Button {
                    button: 1,
                    down: true
                },
                Cmd::Motion(Pos::new(3, 3)),
                Cmd::Motion(Pos::new(4, 4)),
                Cmd::Motion(Pos::new(5, 5)),
                Cmd::Leave,
                Cmd::Motion(Pos::new(6, 6)),
            ]
        );
    }

    #[test]
    fn a_held_button_keeps_queued_motion_runs_until_it_is_let_go() {
        let m = |x| Cmd::Motion(Pos::new(x, 0));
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
        assert_eq!(coalesce(&mut cmds, &st, keep(10, 10)), 1);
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
        // More than fit: as many as fit, evenly spread on a straight run,
        // the newest last; of one where none more fits, the newest alone,
        // and of one that turns, the turn.
        let mut long: Vec<Cmd> = (0..13).map(m).collect();
        let mut straight = long.clone();
        assert_eq!(coalesce(&mut long, &st, keep(4, 4)), 9);
        assert_eq!(long, vec![m(2), m(5), m(8), m(12)]);
        assert_eq!(coalesce(&mut straight, &st, keep(1, 4)), 12);
        assert_eq!(straight, vec![m(12)]);
        let corner = |i: i32| Cmd::Motion(Pos::new(i.min(6), (i - 6).max(0)));
        let mut turn: Vec<Cmd> = (1..13).map(corner).collect();
        assert_eq!(coalesce(&mut turn, &st, keep(1, 4)), 10);
        assert_eq!(turn, vec![corner(6), corner(12)]);
        // A button with no evdev mapping does not count as held.
        let mut free = State::new(one());
        run(&mut free, &[Cmd::Enter { x: 0, y: 0 }]);
        let mut cmds = vec![button(9, true), m(1), m(2)];
        assert_eq!(coalesce(&mut cmds, &free, keep(10, 10)), 1);
        assert_eq!(cmds, vec![button(9, true), m(2)]);
    }

    fn keep(all: usize, most: usize) -> Keep {
        Keep { all, most }
    }

    #[test]
    fn pick_keeps_what_fits_or_where_the_stroke_turns() {
        let mut out = vec![7];
        let got = |from, points: &[(i32, i32)], keep, out: &mut Vec<usize>| {
            let how = pick(from, points, keep, out);
            (how, out.clone())
        };
        assert_eq!(
            got(None, &[], keep(2, 4), &mut out),
            (Picked::Whole, vec![])
        );
        let line: Vec<(i32, i32)> = (1..=10).map(|i| (i, 2 * i)).collect();
        assert_eq!(
            got(Some((0, 0)), &line[..3], keep(3, 9), &mut out),
            (Picked::Whole, vec![0, 1, 2])
        );
        // Straight on from the cursor: the newest alone, or as many as fit
        // evenly spread.
        let straight = Picked::Shape { short: false };
        assert_eq!(
            got(Some((0, 0)), &line, keep(1, 9), &mut out),
            (straight, vec![9])
        );
        assert_eq!(
            got(Some((0, 0)), &line, keep(3, 9), &mut out),
            (straight, vec![1, 4, 9])
        );
        // Within the tolerance of a straight line: the same.
        let wobble: Vec<(i32, i32)> = (1..=10).map(|i| (i, i % 2)).collect();
        assert_eq!(
            got(Some((0, 0)), &wobble, keep(1, 9), &mut out),
            (straight, vec![9])
        );
        // From where the cursor is not on the line: where it turns.
        assert_eq!(
            got(Some((9, 0)), &line, keep(1, 9), &mut out),
            (straight, vec![0, 9])
        );
        // An L: its corner, however long its legs.
        let l: Vec<(i32, i32)> = (1..=40)
            .map(|i: i32| (i.min(20), (i - 20).max(0)))
            .collect();
        assert_eq!(
            got(Some((0, 0)), &l, keep(1, 9), &mut out),
            (straight, vec![19, 39])
        );
        // A zigzag, two corners kept of three with room for three: the
        // farthest out first, the newest last, and cut short.
        let zig = [(10, 0), (20, 8), (30, 0), (40, 20), (50, 0)];
        assert_eq!(
            got(Some((0, 0)), &zig, keep(1, 3), &mut out),
            (Picked::Shape { short: true }, vec![2, 3, 4])
        );
        // Nowhere for the cursor yet: from the first, which goes in.
        assert_eq!(
            got(None, &l, keep(1, 9), &mut out),
            (straight, vec![0, 19, 39])
        );
        assert_eq!(
            got(None, &l, keep(1, 1), &mut out),
            (Picked::Shape { short: true }, vec![39])
        );
    }

    /// How far the line through the positions picked passes from the rest.
    fn off_line(from: (i32, i32), points: &[(i32, i32)], picked: &[usize]) -> f64 {
        let (mut a, mut lo, mut off) = (from, 0, 0.0f64);
        for &i in picked {
            for &p in &points[lo..i] {
                off = off.max(off_segment(p, a, points[i]));
            }
            (a, lo) = (points[i], i + 1);
        }
        assert_eq!(lo, points.len(), "the newest goes in");
        off
    }

    fn random() -> impl FnMut(u32) -> i32 {
        let mut seed = 7u32;
        move |n| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 16) % n) as i32
        }
    }

    /// Each pick looked at nearly all the others again where a stroke
    /// trembles in one place or goes to and fro.
    #[test]
    fn a_pick_looks_at_no_position_too_often_whatever_the_stroke() {
        const N: i32 = 9600;
        let mut rnd = random();
        let trembling = (0..N).map(|_| (rnd(3) - 1, rnd(3) - 1)).collect();
        let closing_in = |i: i32| ((N - i) / 8 * (1 - i % 2 * 2), 0);
        let zigzag = |i: i32| (i / 43, (i % 120).min(120 - i % 120));
        let strokes: [Vec<(i32, i32)>; 3] = [
            trembling,
            (1..=N).map(closing_in).collect(),
            (1..=N).map(zigzag).collect(),
        ];
        for (k, stroke) in strokes.iter().enumerate() {
            let mut out = Vec::new();
            let (_, looks) = pick_looks(Some((0, 0)), stroke, keep(1, 256), &mut out);
            let each = looks as f64 / f64::from(N);
            eprintln!("stroke {k}: {each:.1} looks at each, {} in", out.len());
            assert!(each < 32.0, "{each} looks at each of stroke {k}");
            assert!(out.is_sorted_by(|a, b| a < b));
            assert_eq!(out.last(), Some(&(N as usize - 1)));
        }
        // Though it ends early, all that may go in do.
        let mut some = vec![0, 99];
        spread(&mut some, 10);
        assert_eq!(some.len(), 10);
        assert!(some.is_sorted_by(|a, b| a < b), "{some:?}");
        assert!(some.windows(2).all(|w| w[1] - w[0] <= 25), "{some:?}");
    }

    #[test]
    fn the_farthest_from_a_segment_is_a_corner_of_the_outline() {
        let mut rnd = random();
        for round in 0..400 {
            // One place, a line, a small and a large patch.
            let (w, h) = [(1, 1), (30, 1), (3, 3), (200, 90)][round % 4];
            let points: Vec<(i32, i32)> = (0..2 * BLOCK + 5).map(|_| (rnd(w), rnd(h))).collect();
            let outlines = Outlines::new(&points);
            assert_eq!(outlines.ends.len(), 2);
            for block in 0..2 {
                let all = &points[block * BLOCK..(block + 1) * BLOCK];
                let corners = outlines.of(block..block + 1);
                let mut end = || (rnd(300) - 50, rnd(200) - 50);
                let (a, b) = (end(), end());
                let far = |d: f64, p: &(i32, i32)| d.max(off_segment(*p, a, b));
                let of_all = all.iter().fold(0.0, far);
                let of_corners = corners.iter().map(|&i| &points[i]).fold(0.0, far);
                assert!(
                    (of_all - of_corners).abs() < 1e-6,
                    "{of_all} {of_corners} from {a:?} to {b:?} of {all:?}"
                );
            }
        }
    }

    #[test]
    fn a_curve_takes_no_more_positions_than_its_shape_needs() {
        // 1.2 s of a mouse at 8000 Hz.
        let circle: Vec<(i32, i32)> = (1..=9600)
            .map(|i| {
                let (y, x) = (f64::from(i) / 120.0).sin_cos();
                ((120.0 * x).round() as i32, (120.0 * y).round() as i32)
            })
            .collect();
        let mut out = Vec::new();
        let how = pick(Some((120, 0)), &circle, keep(1, 400), &mut out);
        let off = off_line((120, 0), &circle, &out);
        eprintln!("{} in, {off:.2} px off", out.len());
        assert_eq!(how, Picked::Shape { short: false });
        assert!(out.len() <= 360, "{} in", out.len());
        assert!(off <= SHAPE_TOLERANCE, "{off} px off");

        // Whatever the stroke: in order, the newest last, within the
        // tolerance, back and forth on a line too.
        let mut rnd = random();
        let mut found = 0;
        for round in 0..300 {
            let wide = [3, 9, 40][round % 3];
            let mut p = (0, 0);
            let stroke: Vec<(i32, i32)> = (0..200)
                .map(|_| {
                    let half = wide as i32 / 2;
                    p.0 += rnd(wide) - half;
                    p.1 += if round % 2 == 0 { rnd(wide) - half } else { 0 };
                    p
                })
                .collect();
            let Some(along) = fewest(Some((0, 0)), &stroke, 200) else {
                continue;
            };
            found += 1;
            assert!(along.is_sorted_by(|a, b| a < b), "{along:?}");
            let off = off_line((0, 0), &stroke, &along);
            assert!(off <= SHAPE_TOLERANCE, "{off} px off in round {round}");
            assert_eq!(fewest(Some((0, 0)), &stroke, along.len() - 1), None);
            if let Some(first) = fewest(None, &stroke, 200) {
                assert_eq!(first[0], 0);
                assert!(off_line(stroke[0], &stroke, &first) <= SHAPE_TOLERANCE);
            }
        }
        assert!(found > 200, "{found} of 300 strokes");
    }

    #[test]
    fn the_budget_takes_as_many_positions_as_their_cost_allows() {
        let us = Duration::from_micros;
        // SendInput, a third of a millisecond each: one more, or five more
        // picked.
        assert_eq!(InputCost::new(us(350)).keep(), keep(2, 6));
        assert_eq!(InputCost::new(us(50)).keep(), keep(11, 41));
        // Dearer than the budget for each: the newest alone, or three more
        // picked of those SendInput takes 600 µs more for each.
        assert_eq!(InputCost::new(us(600)).keep(), keep(1, 4));
        assert_eq!(InputCost::new(us(900)).keep(), keep(1, 3));
        assert_eq!(InputCost::new(us(5000)).keep(), keep(1, 1));
        assert_eq!(InputCost::new(Duration::ZERO).keep(), keep(501, 2001));
        // Only what the shape takes: none for a straight line.
        assert_eq!(InputCost::new(us(50)).keep_shape(), keep(1, 41));
        assert_eq!(InputCost::new(us(5000)).keep_shape(), keep(1, 1));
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
        assert_eq!(c.keep().all, 2, "nothing measured of more inputs yet");
        // Taken as the cost of each input, the lone one would leave one.
        let mut per_input = InputCost::new(us(350));
        for _ in 0..400 {
            per_input.measured(us(600), 1);
        }
        assert_eq!(per_input.keep().all, 1);
        for _ in 0..400 {
            c.measured_call(us(600 + 20), 2);
            c.measured_call(us(600), 1);
        }
        let (alone, more) = c.micros();
        assert!((alone - 600.0).abs() < 1.0, "{alone}");
        assert!((more - 20.0).abs() < 1.0, "{more}");
        assert!((25..=26).contains(&c.keep().all), "{:?}", c.keep());
        // Linear in the inputs: one more costs what one alone does.
        let mut linear = InputCost::new(us(350));
        for _ in 0..400 {
            linear.measured_call(us(400), 1);
            linear.measured_call(us(1200), 3);
        }
        assert_eq!(linear.keep().all, 2);
        // Faster than the lone one measured: no less than nothing.
        let mut c = InputCost::new(us(350));
        c.measured_call(us(100), 4);
        assert_eq!(c.micros(), (350.0, 350.0 - 350.0 / 32.0));
        c.measured_call(us(5), 0);
        assert_eq!(c.micros(), (350.0, 350.0 - 350.0 / 32.0));
    }

    #[test]
    fn a_cost_measured_dear_is_measured_again_once_it_is_cheap() {
        let us = Duration::from_micros;
        // Another program's mouse hook: a lone SendInput 1400 µs, each
        // input more 1265 µs.
        let mut c = InputCost::new(us(350));
        for _ in 0..200 {
            c.measured_call(us(1400), 1);
            c.measured_call(us(1400 + 3 * 1265), 4);
        }
        assert!((c.micros().1 - 1265.0).abs() < 5.0, "{:?}", c.micros());
        assert_eq!(c.keep().all, 1);
        // The hook is gone: a lone one 730 µs, each more 40 µs. Calls of
        // more go in only as `keep` lets them, 1400 calls a second.
        let mut calls = 0;
        while c.keep().all < 2 || c.micros().1 > 100.0 {
            calls += 1;
            assert!(
                calls < 4 * 1400,
                "after {calls} calls still {:?}",
                c.micros()
            );
            let inputs = c.keep().all.min(2);
            c.measured_call(us(730 + 40 * (inputs as u64 - 1)), inputs);
        }
        eprintln!(
            "measured again after {calls} calls: {:?}, {:?}",
            c.micros(),
            c.keep()
        );
        assert!(calls < 1400, "{calls}");
        // A lone one cheaper than one more was measured at: one more is
        // held to it, and more go in at once from the next stroke on.
        let mut c = InputCost::new(us(350));
        for _ in 0..200 {
            c.measured_call(us(1400), 1);
            c.measured_call(us(1400 + 1265), 2);
        }
        assert_eq!(c.keep().all, 1);
        for _ in 0..200 {
            c.measured_call(us(436), 1);
        }
        let (alone, more) = c.micros();
        assert!(more <= alone && alone < 450.0, "{alone} {more}");
        assert_eq!(c.keep().all, 2);
    }

    #[test]
    fn a_stroke_that_got_dear_does_not_go_by_what_an_input_cost_before() {
        let us = Duration::from_micros;
        // Cheap until the button goes down over a slow program: then 2 ms
        // each, more than the mouse takes to its next move, so that from
        // there on more than one position comes every time.
        let mut c = InputCost::new(us(350));
        for _ in 0..200 {
            c.measured_call(us(100), 1);
        }
        let mut late = 0.0;
        for _ in 0..200 {
            let inputs = c.keep_shape().most.min(3);
            c.measured_call(us(2000 * inputs as u64), inputs);
            late = c.micros().0;
        }
        assert!(late > 1500.0, "still taken to cost {late} µs");
        assert!(c.keep_shape().most <= 2, "{:?}", c.keep_shape());
    }

    /// A circle of radius 100 drawn four times a second, its positions
    /// coming 4500 a second, put in with a button held by an injector whose
    /// calls take `alone` µs and `each` µs more for every input past the
    /// first, every `stall_every`th call `stall` µs more, keeping of what
    /// came at once what `rule` keeps. Returns how far the line through
    /// what went in passes from the circle at most, in pixels; how long the
    /// newest of what came waited at most to go in, in µs (while more came
    /// after it); and how many went in.
    fn draw_circle(
        rule: &mut dyn FnMut(&mut State, &[Pos], &mut Vec<Pos>),
        alone: f64,
        each: f64,
        (stall_every, stall): (usize, f64),
    ) -> (f64, f64, usize) {
        let (cx, cy, r, rate, n) = (500.0, 500.0, 100.0, 4500.0, 4500);
        let at = |j: usize| {
            let a = std::f64::consts::TAU * 4.0 * j as f64 / rate;
            Pos::new(
                (cx + r * a.cos()).round() as i32,
                (cy + r * a.sin()).round() as i32,
            )
        };
        let came = |j: usize| j as f64 * 1e6 / rate;
        let mut st = State::new(one());
        let held = Cmd::Button {
            button: BUTTON_LEFT,
            down: true,
        };
        run(&mut st, &[Cmd::Enter { x: 600, y: 500 }, held]);
        let mut drawn = vec![(600, 500)];
        let (mut t, mut next, mut calls, mut waited) = (0.0f64, 1, 0, 0.0f64);
        let (mut points, mut places) = (Vec::new(), Vec::new());
        while next < n {
            t = t.max(came(next));
            let mut last = next;
            while last + 1 < n && came(last + 1) <= t {
                last += 1;
            }
            points.clear();
            points.extend((next..=last).map(at));
            next = last + 1;
            rule(&mut st, &points, &mut places);
            if places.is_empty() {
                continue;
            }
            calls += 1;
            t += alone + each * (places.len() - 1) as f64;
            if stall_every > 0 && calls % stall_every == 0 {
                t += stall;
            }
            if next < n {
                waited = waited.max(t - came(last));
            }
            drawn.extend(places.iter().map(|p| p.whole()));
        }
        let mut off = 0.0f64;
        for w in drawn.windows(2) {
            for k in 0..=16 {
                let f = f64::from(k) / 16.0;
                let x = f64::from(w[0].0) + f * f64::from(w[1].0 - w[0].0);
                let y = f64::from(w[0].1) + f * f64::from(w[1].1 - w[0].1);
                off = off.max(((x - cx).hypot(y - cy) - r).abs());
            }
        }
        (off, waited, drawn.len() - 1)
    }

    #[test]
    fn a_stroke_keeps_its_shape_where_each_input_is_dear() {
        let us = Duration::from_micros;
        // The rule before: as many as fit in STROKE_BUDGET, evenly spread.
        let before = |each: f64| {
            let most = 1 + (STROKE_BUDGET.as_nanos() as f64 / 1000.0 / each) as usize;
            move |_: &mut State, points: &[Pos], out: &mut Vec<Pos>| {
                out.clear();
                let k = most.clamp(1, points.len());
                out.extend((1..=k).map(|j| points[j * points.len() / k - 1]));
            }
        };
        let now = |each: u64| {
            let keep = InputCost::new(us(each)).keep();
            move |st: &mut State, points: &[Pos], out: &mut Vec<Pos>| {
                st.path(points, keep, out);
            }
        };
        // SendInput with a mouse hook in the way: 1.5 ms a call, 0.6 ms
        // each input more; steady, and every 50th call held up 20 ms.
        for stalls in [(0, 0.0), (50, 20_000.0)] {
            let old = draw_circle(&mut before(600.0), 1500.0, 600.0, stalls);
            let new = draw_circle(&mut now(600), 1500.0, 600.0, stalls);
            eprintln!(
                "stalls {stalls:?}: before {:.2} px off, newest {:.0} µs late, {} in; \
                 now {:.2} px off, {:.0} µs late, {} in",
                old.0, old.1, old.2, new.0, new.1, new.2
            );
            let most_late = 1500.0 + SHAPE_BUDGET.as_secs_f64() * 1e6 + stalls.1 + 1e6 / 4500.0;
            assert!(new.1 <= most_late, "{} µs late", new.1);
            assert!(new.0 <= old.0 + 0.01, "{} px off, {} before", new.0, old.0);
            if stalls.0 > 0 {
                assert!(
                    old.0 > 3.0 && new.0 <= 1.5,
                    "{} px off, {} before",
                    new.0,
                    old.0
                );
                assert!(
                    new.1 <= old.1 + 1000.0,
                    "{} µs late, {} before",
                    new.1,
                    old.1
                );
            }
        }
        // Cheap inputs: every position goes in, as before.
        let mut all = 0;
        let mut every = |st: &mut State, points: &[Pos], out: &mut Vec<Pos>| {
            all += points.len();
            st.path(points, InputCost::new(us(20)).keep(), out);
        };
        let cheap = draw_circle(&mut every, 20.0, 20.0, (0, 0.0));
        let old = draw_circle(&mut before(20.0), 20.0, 20.0, (0, 0.0));
        eprintln!(
            "cheap: {} of {all} in, {:.2} px off, {:.2} before",
            cheap.2, cheap.0, old.0
        );
        assert_eq!(cheap.0, old.0);
    }

    #[test]
    fn a_path_is_the_newest_alone_unless_a_button_is_held() {
        let ps = |p: &[(i32, i32)]| p.iter().map(|&p| Pos::from(p)).collect::<Vec<_>>();
        let mut st = State::new(one());
        let mut out = ps(&[(9, 9)]);
        let burst = ps(&[(1, 1), (2, 2), (2, 2), (4, 4), (5, 5)]);
        assert_eq!(st.path(&burst, keep(10, 10), &mut out), Picked::Newest);
        assert!(out.is_empty());
        assert_eq!(st.ignored.outside, 1);
        run(&mut st, &[Cmd::Enter { x: 0, y: 0 }]);
        assert_eq!(st.path(&burst, keep(10, 10), &mut out), Picked::Newest);
        assert_eq!(out, ps(&[(5, 5)]));
        // Held: each, in order, a position the cursor is at already left out.
        run(
            &mut st,
            &[Cmd::Button {
                button: BUTTON_LEFT,
                down: true,
            }],
        );
        let more = ps(&[(6, 6), (7, 7), (7, 7), (9, 9), (10, 10)]);
        assert_eq!(st.path(&more, keep(10, 10), &mut out), Picked::Whole);
        assert_eq!(out, ps(&[(6, 6), (7, 7), (9, 9), (10, 10)]));
        // More than fit: where it turns from the cursor, the newest last.
        let long: Vec<Pos> = (11..24).map(|i| Pos::new(i, 0)).collect();
        assert_eq!(
            st.path(&long, keep(1, 4), &mut out),
            Picked::Shape { short: false }
        );
        assert_eq!(out, ps(&[(11, 0), (23, 0)]));
        // Let go: the newest alone again.
        run(
            &mut st,
            &[Cmd::Button {
                button: BUTTON_LEFT,
                down: false,
            }],
        );
        st.path(&ps(&[(30, 0), (31, 0)]), keep(10, 10), &mut out);
        assert_eq!(out, ps(&[(31, 0)]));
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
        assert_eq!(st.motion(Pos::new(11, 21)), Some(Pos::new(11, 21)));
        assert_eq!(st.motion(Pos::new(11, 21)), None);
        st.forget_position();
        assert_eq!(st.motion(Pos::new(11, 21)), Some(Pos::new(11, 21)));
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

    fn two_side_by_side() -> Screen {
        Screen::new(vec![rect(0, 0, 1920, 1080), rect(1920, 0, 1920, 1080)]).unwrap()
    }

    fn moved(x: f32, y: f32) -> Op {
        Op::MoveTo { x, y }
    }

    #[test]
    fn leaving_puts_the_cursor_on_the_right_border_of_the_rightmost_monitor() {
        let mut st = State::new(two_side_by_side());
        st.put_away = true;
        // Left by the right end of the first monitor, between the two (a
        // client split around the server): not left there in sight.
        run(&mut st, &[Cmd::Enter { x: 1919, y: 500 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(3839.0, 500.0)]);
        // By the left end of the second, and by the left border.
        run(&mut st, &[Cmd::Enter { x: 1920, y: 700 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(3839.0, 700.0)]);
        run(&mut st, &[Cmd::Enter { x: 0, y: 40 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(3839.0, 40.0)]);
        // At the height it last moved to.
        run(
            &mut st,
            &[Cmd::Enter { x: 0, y: 40 }, Cmd::Motion(Pos::new(3000, 600))],
        );
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(3839.0, 600.0)]);
        // Where it is already, it is put there again: harmless.
        run(&mut st, &[Cmd::Enter { x: 3839, y: 300 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(3839.0, 300.0)]);
        assert_eq!(st.ignored, Ignored::default());
    }

    #[test]
    fn leaving_keeps_the_cursor_off_the_corners() {
        let mut st = State::new(two_side_by_side());
        st.put_away = true;
        let clear = CORNER_CLEAR as f32;
        run(&mut st, &[Cmd::Enter { x: 1919, y: 0 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(3839.0, clear)]);
        run(&mut st, &[Cmd::Enter { x: 1919, y: 1079 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(3839.0, 1079.0 - clear)]);
        // A monitor too low to keep both corners clear: its middle.
        let low = Screen::new(vec![rect(0, 0, 1920, 1080), rect(1920, 0, 800, 50)]).unwrap();
        let mut st = State::new(low);
        st.put_away = true;
        run(&mut st, &[Cmd::Enter { x: 100, y: 1000 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(2719.0, 24.0)]);
    }

    #[test]
    fn leaving_picks_the_rightmost_monitor_nearest_the_height_it_left_at() {
        // A big monitor and a laptop right of it, lower down; the screen's
        // top left is off both.
        let s = Screen::new(vec![rect(0, 0, 2560, 1440), rect(2560, 458, 1512, 982)]).unwrap();
        let mut st = State::new(s);
        st.put_away = true;
        run(&mut st, &[Cmd::Enter { x: 2559, y: 100 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(4071.0, 490.0)]);
        // Two stacked with the same right border: the one at that height.
        let stacked = Screen::new(vec![rect(0, 0, 1920, 1080), rect(0, 1080, 1920, 1080)]).unwrap();
        let mut st = State::new(stacked);
        st.put_away = true;
        run(&mut st, &[Cmd::Enter { x: 0, y: 1500 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(1919.0, 1500.0)]);
        run(&mut st, &[Cmd::Enter { x: 0, y: 200 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(1919.0, 200.0)]);
        // Monitors left of the screen's origin.
        let left = Screen::new(vec![rect(-1920, 0, 1920, 1080), rect(0, 0, 1920, 1080)]).unwrap();
        let mut st = State::new(left);
        st.put_away = true;
        run(&mut st, &[Cmd::Enter { x: 1919, y: 300 }]);
        assert_eq!(run(&mut st, &[Cmd::Leave]), [moved(1919.0, 300.0)]);
    }

    #[test]
    fn a_drag_that_leaves_stays_where_it_crossed() {
        let down = |down| Cmd::Button { button: 1, down };
        let mut st = State::new(two_side_by_side());
        st.put_away = true;
        // The server lets go of the button just before the Leave: the drop
        // is where the cursor crossed, and it stays there.
        let out = run(
            &mut st,
            &[
                Cmd::Enter { x: 100, y: 100 },
                down(true),
                Cmd::Motion(Pos::new(1919, 500)),
                down(false),
                Cmd::Leave,
            ],
        );
        assert_eq!(
            out,
            [
                moved(100.0, 100.0),
                Op::Button {
                    code: BTN_LEFT,
                    down: true
                },
                moved(1919.0, 500.0),
                Op::Button {
                    code: BTN_LEFT,
                    down: false
                },
            ]
        );
        // The button still held as it leaves: let go there, not moved.
        run(&mut st, &[Cmd::Enter { x: 100, y: 100 }, down(true)]);
        let mut path = Vec::new();
        st.path(
            &[Pos::new(1900, 400), Pos::new(1919, 400)],
            keep(5, 5),
            &mut path,
        );
        assert_eq!(
            run(&mut st, &[Cmd::Leave]),
            [Op::Button {
                code: BTN_LEFT,
                down: false
            }]
        );
        // A button clicked and let go before moving on: put away again.
        let out = run(
            &mut st,
            &[
                Cmd::Enter { x: 100, y: 100 },
                down(true),
                down(false),
                Cmd::Motion(Pos::new(1919, 600)),
                Cmd::Leave,
            ],
        );
        assert_eq!(out.last(), Some(&moved(3839.0, 600.0)));
    }

    #[test]
    fn the_cursor_is_put_away_only_as_it_leaves_and_only_where_it_cannot_be_hidden() {
        let mut st = State::new(two_side_by_side());
        assert_eq!(st.put_away, !cfg!(windows));
        st.put_away = true;
        assert!(run(&mut st, &[Cmd::Leave]).is_empty(), "never here");
        run(&mut st, &[Cmd::Enter { x: 1919, y: 500 }]);
        assert!(run(&mut st, &[Cmd::Disconnected]).is_empty(), "no server");
        run(&mut st, &[Cmd::Enter { x: 1919, y: 500 }, Cmd::Leave]);
        assert!(run(&mut st, &[Cmd::Leave]).is_empty(), "away already");
        // Where a window hides it (Windows), it stays where it crossed.
        st.put_away = false;
        run(&mut st, &[Cmd::Enter { x: 1919, y: 500 }]);
        assert!(run(&mut st, &[Cmd::Leave]).is_empty());
    }

    #[test]
    fn nothing_is_injected_before_enter_or_after_leave() {
        let mut st = State::new(one());
        // Putting the cursor away as it leaves has tests of its own.
        st.put_away = false;
        let out = run(
            &mut st,
            &[
                Cmd::Motion(Pos::new(5, 5)),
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
                Cmd::Motion(Pos::new(11, 21)),
                Cmd::Leave,
                Cmd::Motion(Pos::new(12, 22)),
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
        // Putting the cursor away as it leaves has tests of its own.
        st.put_away = false;
        let out = run(
            &mut st,
            &[
                Cmd::Enter { x: 10, y: 20 },
                Cmd::Motion(Pos::new(10, 20)),
                Cmd::Motion(Pos::new(11, 21)),
                Cmd::Motion(Pos::new(11, 21)),
                // Both land on the right edge.
                Cmd::Motion(Pos::new(1919, 21)),
                Cmd::Motion(Pos::new(1930, 21)),
                Cmd::Leave,
                Cmd::Enter { x: 1919, y: 21 },
                Cmd::Motion(Pos::new(1919, 21)),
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
        let back = [Cmd::Motion(Pos::new(11, 21))];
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

    #[test]
    fn the_wheel_turns_the_other_way_only_when_reversed() {
        let w = WHEEL_DELTA;
        for (dx, dy, plain, reversed) in [
            (0, w, (0, -w), (0, w)),
            (0, -2 * w, (0, 2 * w), (0, -2 * w)),
            (w, 0, (w, 0), (-w, 0)),
            (-30, 60, (-30, -60), (30, 60)),
            (0, i32::MIN, (0, i32::MAX), (0, i32::MIN)),
        ] {
            let op = |(dx, dy)| Some(Op::Scroll { dx, dy });
            assert_eq!(scroll_of(dx, dy, false), op(plain), "{dx} {dy}");
            assert_eq!(scroll_of(dx, dy, true), op(reversed), "{dx} {dy}");
        }
        assert_eq!(scroll_of(0, 0, false), None);
        assert_eq!(scroll_of(0, 0, true), None);
    }
}
